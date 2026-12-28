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
use crate::error::{Result, RuntimeError};
use crate::handoff::{HandoffMessage, HandoffPacket};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// How many bytes of parsed session records are inspected when building a
/// picker row. Titles come from the head of the file, never from a full read.
const HEAD_PREVIEW_BYTES: u64 = 16 * 1024;

/// Largest single JSONL record the head scan will parse. Codex opens every
/// session with an 18 KB `session_meta` line and interleaves multi-kilobyte
/// developer/tool blobs before the first prompt; a scan that stops at the first
/// oversized line never reaches a user message and titles the whole session
/// `<uuid> (no user messages)`.
const HEAD_MAX_RECORD_BYTES: u64 = 8 * 1024;

/// Hard ceiling on raw bytes consumed while skipping oversized records, so one
/// pathological file cannot stall discovery.
const HEAD_MAX_RAW_BYTES: u64 = 1024 * 1024;

/// Chunk size used when reading a session file backwards for its excerpt.
const EXCERPT_CHUNK_BYTES: usize = 8 * 1024;

/// How far back the excerpt scanner reads. Excerpts are display/search hints,
/// not retrieval: a bounded tail keeps discovery fast on multi-hundred-MiB
/// journals while still covering a large newest message and its neighbours.
/// Full-content search is separate and uncapped.
const MAX_EXCERPT_SCAN_BYTES: u64 = 256 * 1024;

/// Chunk size used by full-content streaming search. Memory stays at one
/// chunk plus the overlap needed to match a needle across a chunk boundary.
const SEARCH_CHUNK_BYTES: usize = 64 * 1024;

/// Longest searchable excerpt kept per session row.
const MAX_EXCERPT_CHARS: usize = 400;

/// Session files larger than this are not read end-to-end when resuming; only
/// a bounded tail is inspected.
const MAX_FULL_INTENT_READ_BYTES: u64 = 2 * 1024 * 1024;

/// Tail window used for session files above [`MAX_FULL_INTENT_READ_BYTES`].
const INTENT_TAIL_BYTES: u64 = 1024 * 1024;

/// How many trailing user messages are carried into a handoff packet.
pub const HANDOFF_MAX_USER_MESSAGES: usize = 6;
const MAX_USER_MESSAGES: usize = HANDOFF_MAX_USER_MESSAGES;

/// Approximate character budget for a verbatim intent packet.
const MAX_INTENT_CHARS: usize = 2000;

/// Longest title preview shown in a pane or session picker.
const MAX_TITLE_CHARS: usize = 160;

/// Where a resumable session came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionSource {
    MorpheusTab,
    Pi,
    Omp,
    Claude,
    Codex,
    Reasonix,
    Agy,
    Qwen,
}

impl SessionSource {
    /// Short prefix used in a session's full label.
    pub fn prefix(&self) -> &'static str {
        match self {
            Self::MorpheusTab => "morpheus",
            Self::Pi => "pi",
            Self::Omp => "omp",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Reasonix => "reasonix",
            Self::Agy => "agy",
            Self::Qwen => "qwen-code",
        }
    }

    /// Return `true` when `filter` matches this session source (case-insensitive),
    /// accepting both `"qwen"` and `"qwen-code"` for [`Self::Qwen`].
    pub fn matches_harness_filter(&self, filter: &str) -> bool {
        let normalized = filter.trim();
        if normalized.is_empty() {
            return true;
        }
        if self.prefix().eq_ignore_ascii_case(normalized) {
            return true;
        }
        matches!(self, Self::Qwen) && normalized.eq_ignore_ascii_case("qwen")
    }

    /// Resolve the searchable file on the scanning thread. Morpheus keeps
    /// the ledger as its stable ID even when the transcript is available.
    pub fn search_path<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, Path> {
        if *self == Self::MorpheusTab {
            if let Some(transcript) = transcript_for_log(path).filter(|p| p.is_file()) {
                return std::borrow::Cow::Owned(transcript);
            }
        }
        if *self == Self::Agy
            && path.file_name().and_then(|n| n.to_str()) == Some("transcript.jsonl")
        {
            let full = path.with_file_name("transcript_full.jsonl");
            if full.is_file() {
                return std::borrow::Cow::Owned(full);
            }
        }
        std::borrow::Cow::Borrowed(path)
    }
}

/// Speaker role for a display-only conversation preview entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewRole {
    User,
    Assistant,
}

/// One tool invocation captured inside a replayed assistant turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayToolCall {
    pub tool: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// One display-only message extracted from a resumable session transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewMessage {
    pub role: PreviewRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Opaque native id on a completed ACP reply. Scoped to the harness in
    /// `label`, never a Morpheus tab name or part of the prompt text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ReplayToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
    /// The model's reasoning stream for this turn, when the harness exposed it.
    /// Persisted so the TUI can show it again (collapsed) after the turn ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<String>,
}

/// Bounded tail preview of a resumed conversation for visual orientation only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationPreview {
    pub messages: Vec<PreviewMessage>,
    pub total_messages: usize,
    pub truncated: bool,
}

/// Full-fidelity conversation replay parsed from a Morpheus or foreign `.jsonl`
/// session for native UI rendering without re-sending the history on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationReplay {
    pub messages: Vec<PreviewMessage>,
    pub total_messages: usize,
    pub total_tools: usize,
    pub source_bytes: u64,
    pub truncated: bool,
}

/// Stable path for a Morpheus tab's lightweight visual transcript log.
pub fn morpheus_transcript_path(state_dir: &Path, host: &str, tab: &str) -> PathBuf {
    state_dir
        .join("transcripts")
        .join(format!("{host}-{tab}.jsonl"))
}

/// Stable path for a Morpheus tab's sight ledger log.
pub fn morpheus_ledger_path(state_dir: &Path, host: &str, tab: &str) -> PathBuf {
    state_dir.join("logs").join(format!("{host}-{tab}.jsonl"))
}

/// Keep host/tab/file names printable and path-safe. Matches
/// `morpheus-cli/src/main.rs::sanitize_segment` byte-for-byte.
fn sanitize_tab_segment(input: &str, fallback: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-');
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned.to_string()
    }
}

/// Canonicalize the part of a path that exists, then re-attach the rest.
/// Matches `morpheus-cli/src/main.rs::canonical_workspace` byte-for-byte.
pub(crate) fn canonical_workspace_path(dir: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(dir) {
        return canonical;
    }
    let absolute = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute.clone();
    loop {
        if let Ok(base) = std::fs::canonicalize(&current) {
            let mut out = base.clone();
            for part in tail.iter().rev() {
                if part.as_os_str() == std::ffi::OsStr::new(".") {
                    continue;
                }
                if part.as_os_str() == std::ffi::OsStr::new("..") {
                    out.pop();
                    continue;
                }
                out.push(part);
            }
            return out;
        }
        let step = current
            .components()
            .next_back()
            .map(|component| match component {
                std::path::Component::Normal(name) => (true, Some(name.to_os_string())),
                std::path::Component::ParentDir => (true, Some(std::ffi::OsString::from(".."))),
                std::path::Component::CurDir => (true, None),
                _ => (false, None),
            });
        match step {
            Some((true, Some(part))) => {
                tail.push(part);
                current.pop();
            }
            Some((true, None)) => {
                current.pop();
            }
            _ => return absolute,
        }
    }
}

/// A stable, workspace-scoped default tab name matching `morpheus-cli`'s
/// `default_tab_for` byte-for-byte.
pub fn default_tab_for_workspace(workspace: &Path) -> String {
    let canonical = canonical_workspace_path(workspace);
    let name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session");
    let slug = sanitize_tab_segment(name, "session");
    let digest = crate::sha256_hex(canonical.to_string_lossy().as_bytes());
    format!("{slug}-{}", &digest[..8])
}

/// Outcome of migrating a Morpheus tab's persisted transcript and sight ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabRenameReport {
    pub moved_transcript: bool,
    pub moved_ledger: bool,
}

fn validate_tab_segment(label: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
        || value == "."
        || value == ".."
    {
        return Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {label}: {value:?}"),
        )));
    }
    let mut comps = Path::new(value).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {label}: {value:?}"),
        ))),
    }
}

fn path_exists_no_follow(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RuntimeError::Io(err)),
    }
}

/// Return `true` if either the visual transcript or sight ledger for `(host, tab)`
/// already exists on disk (including symlinks).
pub fn morpheus_tab_exists(state_dir: &Path, host: &str, tab: &str) -> Result<bool> {
    validate_tab_segment("host", host)?;
    validate_tab_segment("tab", tab)?;
    Ok(
        path_exists_no_follow(&morpheus_transcript_path(state_dir, host, tab))?
            || path_exists_no_follow(&morpheus_ledger_path(state_dir, host, tab))?,
    )
}

fn open_and_lock_existing(path: &Path) -> Result<Option<File>> {
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => {
            file.lock()?;
            Ok(Some(file))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            let file = File::open(path)?;
            file.lock()?;
            Ok(Some(file))
        }
        Err(err) => Err(RuntimeError::Io(err)),
    }
}

fn is_hard_link_unsupported(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        if let Some(code) = err.raw_os_error() {
            if matches!(code, 18 | 31 | 38 | 45 | 78 | 95) {
                return true;
            }
        }
    }
    false
}

/// Migrate a Morpheus tab's visual transcript and sight ledger from `old_tab`
/// to `new_tab` without clobbering existing files or splitting history.
///
/// Fails closed with `ErrorKind::AlreadyExists` if either destination file
/// (or symlink) already exists. Preserves exact ledger bytes so
/// `SightLedger::verify_chain()` stays valid.
pub fn rename_morpheus_tab(
    state_dir: &Path,
    host: &str,
    old_tab: &str,
    new_tab: &str,
) -> Result<TabRenameReport> {
    validate_tab_segment("host", host)?;
    validate_tab_segment("old_tab", old_tab)?;
    validate_tab_segment("new_tab", new_tab)?;
    if old_tab == new_tab {
        return Ok(TabRenameReport {
            moved_transcript: false,
            moved_ledger: false,
        });
    }

    let old_transcript = morpheus_transcript_path(state_dir, host, old_tab);
    let new_transcript = morpheus_transcript_path(state_dir, host, new_tab);
    let old_ledger = morpheus_ledger_path(state_dir, host, old_tab);
    let new_ledger = morpheus_ledger_path(state_dir, host, new_tab);

    if path_exists_no_follow(&new_transcript)? {
        return Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "target tab '{new_tab}' transcript already exists: {}",
                new_transcript.display()
            ),
        )));
    }
    if path_exists_no_follow(&new_ledger)? {
        return Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "target tab '{new_tab}' ledger already exists: {}",
                new_ledger.display()
            ),
        )));
    }

    let transcript_lock = open_and_lock_existing(&old_transcript)?;
    let ledger_lock = open_and_lock_existing(&old_ledger)?;
    let moved_transcript = transcript_lock.is_some();
    let moved_ledger = ledger_lock.is_some();

    let mut moves: Vec<(&Path, &Path)> = Vec::with_capacity(2);
    if moved_transcript {
        moves.push((&old_transcript, &new_transcript));
    }
    if moved_ledger {
        moves.push((&old_ledger, &new_ledger));
    }
    if moves.is_empty() {
        return Ok(TabRenameReport {
            moved_transcript: false,
            moved_ledger: false,
        });
    }

    // Phase 1: hard-link all existing source files to their destinations first.
    let mut linked: Vec<(&Path, &Path)> = Vec::with_capacity(moves.len());
    let mut hard_link_err: Option<std::io::Error> = None;
    for &(src, dst) in &moves {
        match std::fs::hard_link(src, dst) {
            Ok(()) => linked.push((src, dst)),
            Err(err) => {
                for &(_, prev_dst) in &linked {
                    let _ = std::fs::remove_file(prev_dst);
                }
                hard_link_err = Some(err);
                break;
            }
        }
    }

    if let Some(err) = hard_link_err {
        if !is_hard_link_unsupported(&err) {
            return Err(RuntimeError::Io(err));
        }
        // Fallback for filesystems without hard-link support: non-clobbering
        // rename with rollback.
        let mut renamed: Vec<(&Path, &Path)> = Vec::with_capacity(moves.len());
        for &(src, dst) in &moves {
            if path_exists_no_follow(dst)? {
                for &(prev_src, prev_dst) in renamed.iter().rev() {
                    let _ = std::fs::rename(prev_dst, prev_src);
                }
                return Err(RuntimeError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("target path already exists: {}", dst.display()),
                )));
            }
            if let Err(rename_err) = std::fs::rename(src, dst) {
                for &(prev_src, prev_dst) in renamed.iter().rev() {
                    let _ = std::fs::rename(prev_dst, prev_src);
                }
                return Err(RuntimeError::Io(rename_err));
            }
            renamed.push((src, dst));
        }
        drop(ledger_lock);
        drop(transcript_lock);
        return Ok(TabRenameReport {
            moved_transcript,
            moved_ledger,
        });
    }

    // Phase 2: unlink source paths only after every destination link succeeded.
    let mut unlinked: Vec<(&Path, &Path)> = Vec::with_capacity(moves.len());
    for (idx, &(src, dst)) in moves.iter().enumerate() {
        if let Err(err) = std::fs::remove_file(src) {
            for &(prev_src, prev_dst) in unlinked.iter().rev() {
                if std::fs::hard_link(prev_dst, prev_src).is_ok() {
                    let _ = std::fs::remove_file(prev_dst);
                }
            }
            let _ = std::fs::remove_file(dst);
            for &(_, rem_dst) in moves.iter().skip(idx + 1) {
                let _ = std::fs::remove_file(rem_dst);
            }
            return Err(RuntimeError::Io(err));
        }
        unlinked.push((src, dst));
    }

    drop(ledger_lock);
    drop(transcript_lock);
    Ok(TabRenameReport {
        moved_transcript,
        moved_ledger,
    })
}

fn normalize_preview_message(mut record: PreviewMessage) -> Option<PreviewMessage> {
    let trimmed = record.text.trim();
    if trimmed.is_empty()
        && record.tools.is_empty()
        && record
            .thought
            .as_deref()
            .is_none_or(|t| t.trim().is_empty())
    {
        return None;
    }
    if trimmed.len() != record.text.len() {
        record.text = trimmed.to_string();
    }
    for field in [&mut record.footer, &mut record.thought] {
        if let Some(value) = field {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                *field = None;
            } else if trimmed.len() != value.len() {
                *value = trimmed.to_string();
            }
        }
    }
    Some(record)
}

fn write_transcript_lines_create_new_with_meta(
    path: &Path,
    meta_lines: &[String],
    messages: &[PreviewMessage],
) -> Result<bool> {
    let mut msg_payload = Vec::new();
    for msg in messages {
        let Some(clean) = normalize_preview_message(msg.clone()) else {
            continue;
        };
        serde_json::to_writer(&mut msg_payload, &clean)?;
        msg_payload.push(b'\n');
    }
    if msg_payload.is_empty() {
        return Ok(false);
    }
    let mut payload = Vec::with_capacity(
        msg_payload.len() + meta_lines.iter().map(|l| l.len() + 1).sum::<usize>(),
    );
    for meta in meta_lines {
        let trimmed = meta.trim();
        if !trimmed.is_empty() {
            payload.extend_from_slice(trimmed.as_bytes());
            payload.push(b'\n');
        }
    }
    payload.extend_from_slice(&msg_payload);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    if let Err(err) = file
        .lock()
        .and_then(|()| file.write_all(&payload))
        .and_then(|()| file.flush())
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(RuntimeError::Io(err));
    }
    Ok(true)
}

/// Write a brand-new visual transcript file for `(host, tab)` without clobbering
/// an existing transcript. Returns `Ok(false)` when `messages` contains no
/// non-empty entries.
pub fn seed_morpheus_transcript(
    state_dir: &Path,
    host: &str,
    tab: &str,
    messages: &[PreviewMessage],
) -> Result<bool> {
    seed_morpheus_transcript_with_workspace(state_dir, host, tab, messages, None)
}

/// Write a brand-new visual transcript file for `(host, tab)` with an optional
/// leading `session_meta` workspace record placed on line 1 (before any
/// messages, so it always sits within `HEAD_PREVIEW_BYTES`).
pub fn seed_morpheus_transcript_with_workspace(
    state_dir: &Path,
    host: &str,
    tab: &str,
    messages: &[PreviewMessage],
    workspace: Option<&Path>,
) -> Result<bool> {
    validate_tab_segment("host", host)?;
    validate_tab_segment("tab", tab)?;
    let path = morpheus_transcript_path(state_dir, host, tab);
    if path_exists_no_follow(&path)? {
        return Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("target transcript already exists: {}", path.display()),
        )));
    }
    let meta_lines = match workspace {
        Some(ws) => {
            let canonical = canonical_workspace_path(ws);
            let workspace_str = canonical.to_string_lossy().into_owned();
            #[derive(Serialize)]
            struct SessionMeta<'a> {
                kind: &'static str,
                workspace: &'a str,
            }
            let line = serde_json::to_string(&SessionMeta {
                kind: "session_meta",
                workspace: &workspace_str,
            })?;
            vec![line]
        }
        None => Vec::new(),
    };
    write_transcript_lines_create_new_with_meta(&path, &meta_lines, messages)
}

/// Copy conversation `PreviewMessage` rows from `old_tab` into a brand-new fork
/// tab transcript `new_tab` with `acp_session_id` cleared and any child
/// `session_lineage` header omitted.
///
/// Fails closed with `ErrorKind::AlreadyExists` if either destination transcript
/// or destination ledger already exists (or `old_tab == new_tab`). Returns
/// `Ok(false)` if the source transcript does not exist or has no messages.
pub fn copy_morpheus_transcript_for_fork(
    state_dir: &Path,
    host: &str,
    old_tab: &str,
    new_tab: &str,
) -> Result<bool> {
    validate_tab_segment("host", host)?;
    validate_tab_segment("old_tab", old_tab)?;
    validate_tab_segment("new_tab", new_tab)?;
    if old_tab == new_tab {
        return Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("cannot fork tab '{old_tab}' onto itself"),
        )));
    }
    let old_transcript = morpheus_transcript_path(state_dir, host, old_tab);
    let new_transcript = morpheus_transcript_path(state_dir, host, new_tab);
    let new_ledger = morpheus_ledger_path(state_dir, host, new_tab);

    if path_exists_no_follow(&new_transcript)? {
        return Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "target fork tab '{new_tab}' transcript already exists: {}",
                new_transcript.display()
            ),
        )));
    }
    if path_exists_no_follow(&new_ledger)? {
        return Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "target fork tab '{new_tab}' ledger already exists: {}",
                new_ledger.display()
            ),
        )));
    }

    let file = match File::open(&old_transcript) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(RuntimeError::Io(err)),
    };
    file.lock_shared()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw = Vec::with_capacity(4096);
    let mut meta_lines: Vec<String> = Vec::new();
    let mut messages: Vec<PreviewMessage> = Vec::new();
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if bytes_contain(trimmed.as_bytes(), b"\"session_lineage\"")
            || bytes_contain(trimmed.as_bytes(), b"\"session_meta\"")
        {
            if let Ok(row) = serde_json::from_str::<Value>(trimmed) {
                match row.get("kind").and_then(Value::as_str) {
                    Some("session_lineage") => continue,
                    Some("session_meta") => {
                        meta_lines.push(trimmed.to_string());
                        continue;
                    }
                    _ => {}
                }
            }
        }
        let Ok(mut msg) = serde_json::from_str::<PreviewMessage>(trimmed) else {
            continue;
        };
        msg.acp_session_id = None;
        messages.push(msg);
    }
    write_transcript_lines_create_new_with_meta(&new_transcript, &meta_lines, &messages)
}

/// Append one user or assistant message to a Morpheus tab's visual transcript.
///
/// This file is strictly for local UI orientation on `/resume` and never enters
/// the formally verified sight ledger or model prompt unless explicitly requested.
pub fn append_morpheus_transcript_turn(
    state_dir: &Path,
    host: &str,
    tab: &str,
    role: PreviewRole,
    label: Option<&str>,
    text: &str,
) -> Result<()> {
    append_morpheus_transcript_turn_rich(state_dir, host, tab, role, label, text, &[], None, None)
}

/// Append one user or assistant message along with its tool calls and footer
/// metadata to a Morpheus tab's visual transcript.
#[allow(clippy::too_many_arguments)]
pub fn append_morpheus_transcript_turn_rich(
    state_dir: &Path,
    host: &str,
    tab: &str,
    role: PreviewRole,
    label: Option<&str>,
    text: &str,
    tools: &[ReplayToolCall],
    footer: Option<&str>,
    thought: Option<&str>,
) -> Result<()> {
    append_morpheus_transcript_message(
        state_dir,
        host,
        tab,
        PreviewMessage {
            role,
            label: label.map(str::to_string),
            acp_session_id: None,
            text: text.to_string(),
            tools: tools.to_vec(),
            model: None,
            footer: footer.map(str::to_string),
            thought: thought.map(str::to_string),
        },
    )
}

/// Append a transcript row, retaining the native session binding when known.
pub fn append_morpheus_transcript_message(
    state_dir: &Path,
    host: &str,
    tab: &str,
    mut record: PreviewMessage,
) -> Result<()> {
    let PreviewMessage {
        text,
        tools,
        thought,
        footer,
        ..
    } = &mut record;
    let trimmed = text.trim();
    if trimmed.is_empty()
        && tools.is_empty()
        && thought.as_deref().is_none_or(|t| t.trim().is_empty())
    {
        return Ok(());
    }
    let path = morpheus_transcript_path(state_dir, host, tab);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if trimmed.len() != text.len() {
        *text = trimmed.to_string();
    }
    for field in [footer, thought] {
        if let Some(value) = field {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                *field = None;
            } else if trimmed.len() != value.len() {
                *value = trimmed.to_string();
            }
        }
    }
    // Serialize first, then append under an exclusive lock with one write.
    // Several TUI turns (and several windows sharing a profile) can race here;
    // without the lock their JSON chunks interleave and the line becomes
    // unparseable, which silently drops history from `/resume` and `/tree`.
    let mut line = serde_json::to_vec(&record)?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    file.lock()?;
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

/// Durable parent-child lineage metadata for Morpheus-created child sessions.
///
/// Replaces permanent reliance on tab-name heuristics (`-reviewer`,
/// `-implementer`) for new child sessions while keeping heuristics for legacy
/// transcripts that predate this header.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLineage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The exact plan step id, absent for a direct dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// Extended transcript header. Keep the original five-field SessionLineage
/// literal and record_session_lineage API usable by existing callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLineageRecord {
    #[serde(flatten)]
    pub lineage: SessionLineage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_conversation_id: Option<String>,
}

impl std::ops::Deref for SessionLineageRecord {
    type Target = SessionLineage;

    fn deref(&self) -> &Self::Target {
        &self.lineage
    }
}

impl SessionLineageRecord {
    pub fn delegated(
        parent: &str,
        root: Option<&str>,
        role: &str,
        step: Option<&str>,
        run: Option<&str>,
    ) -> Self {
        let parent = if parent.trim().is_empty() {
            "main"
        } else {
            parent.trim()
        };
        // Step ids are model output, never path components. Keep a stable tab
        // across retries and resume, distinct across runs and parallel readers.
        let tab = match step {
            Some(id) => {
                let digest =
                    crate::sha256_hex(format!("{}\0{id}", run.unwrap_or_default()).as_bytes());
                format!("{parent}-{}-{role}", &digest[..16])
            }
            None => format!("{parent}-{role}"),
        };
        Self {
            lineage: SessionLineage {
                parent_conversation_id: Some(parent.into()),
                agent_id: Some(tab),
                task_id: step.map(str::to_owned),
                run_id: run.map(str::to_owned),
                role: Some(role.into()),
            },
            root_conversation_id: Some(root.unwrap_or(parent).into()),
        }
    }

    fn has_parent(&self) -> bool {
        self.parent_conversation_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
    }

    /// Bind the transport metadata to the actual child before writing. Never
    /// open a path supplied by the metadata.
    pub fn record_child(&self, engine: &MorpheusEngine, role: &str) -> Result<()> {
        if self.has_parent()
            && self
                .root_conversation_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
            && self.parent_conversation_id.as_deref() != Some(engine.tab())
            && self.agent_id.as_deref() == Some(engine.tab())
            && self.role.as_deref() == Some(role)
        {
            write_lineage_record(engine.state_dir(), engine.host(), engine.tab(), self)?;
        }
        Ok(())
    }
}

fn lineage_header(bytes: &[u8]) -> Option<SessionLineageRecord> {
    // A legacy tab may already have turns before its first explicit header.
    bytes.split(|&b| b == b'\n').find_map(|line| {
        if !bytes_contain(line, b"\"session_lineage\"") {
            return None;
        }
        let row: Value = serde_json::from_slice(line).ok()?;
        if row["kind"] != "session_lineage" {
            return None;
        }
        serde_json::from_value(row)
            .ok()
            .filter(SessionLineageRecord::has_parent)
    })
}

/// Only delegation needs to inherit a resumed tab's root. Use the same
/// bounded header window as paired transcript discovery.
pub(crate) fn inherited_session_root(state_dir: &Path, host: &str, tab: &str) -> Option<String> {
    let file = File::open(morpheus_transcript_path(state_dir, host, tab)).ok()?;
    let mut reader = BufReader::with_capacity(EXCERPT_CHUNK_BYTES, file);
    let lineage = lineage_header(reader.fill_buf().ok()?)?;
    lineage
        .root_conversation_id
        .filter(|id| !id.trim().is_empty())
        .or(lineage.lineage.parent_conversation_id)
}

/// Record durable lineage metadata in a Morpheus tab's transcript so
/// discovery and `/resume` classify child sessions explicitly without relying
/// solely on naming conventions.
pub fn record_session_lineage(
    state_dir: &Path,
    host: &str,
    tab: &str,
    lineage: &SessionLineage,
) -> Result<()> {
    write_lineage_record(
        state_dir,
        host,
        tab,
        &SessionLineageRecord {
            lineage: lineage.clone(),
            root_conversation_id: None,
        },
    )
}

fn write_lineage_record(
    state_dir: &Path,
    host: &str,
    tab: &str,
    lineage: &SessionLineageRecord,
) -> Result<()> {
    let path = morpheus_transcript_path(state_dir, host, tab);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[derive(Serialize)]
    struct Header<'a> {
        kind: &'static str,
        #[serde(flatten)]
        lineage: &'a SessionLineageRecord,
    }
    let mut line = serde_json::to_vec(&Header {
        kind: "session_lineage",
        lineage,
    })?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    file.lock()?;
    // A retry, repair or repeated direct dispatch reuses the same session.
    // Keep the transcript header unique under the same lock as turn writers.
    if file.metadata()?.len() != 0 {
        let mut reader = BufReader::with_capacity(EXCERPT_CHUNK_BYTES, &file);
        let head = reader.fill_buf()?;
        if head.starts_with(&line) || lineage_header(head).as_ref() == Some(lineage) {
            return Ok(());
        }
    }
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

fn session_meta_workspace(bytes: &[u8]) -> Option<String> {
    bytes.split(|&b| b == b'\n').find_map(|line| {
        if !bytes_contain(line, b"\"session_meta\"") {
            return None;
        }
        let row: Value = serde_json::from_slice(line).ok()?;
        if row.get("kind").and_then(Value::as_str) != Some("session_meta") {
            return None;
        }
        row.get("workspace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|ws| !ws.is_empty())
            .map(str::to_string)
    })
}

/// Record durable workspace attribution in a Morpheus tab's transcript as one
/// idempotent `{"kind":"session_meta","workspace":"<canonical>"}` line.
pub fn record_morpheus_session_workspace(
    state_dir: &Path,
    host: &str,
    tab: &str,
    workspace: &Path,
) -> Result<()> {
    validate_tab_segment("host", host)?;
    validate_tab_segment("tab", tab)?;
    let canonical = canonical_workspace_path(workspace);
    let workspace_str = canonical.to_string_lossy().into_owned();
    let path = morpheus_transcript_path(state_dir, host, tab);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[derive(Serialize)]
    struct SessionMeta<'a> {
        kind: &'static str,
        workspace: &'a str,
    }
    let mut line = serde_json::to_vec(&SessionMeta {
        kind: "session_meta",
        workspace: &workspace_str,
    })?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    file.lock()?;
    let len = file.metadata()?.len();
    if len != 0 {
        let mut head = vec![0u8; (len as usize).min(64 * 1024)];
        let n = file.read(&mut head)?;
        head.truncate(n);
        if head.starts_with(&line)
            || session_meta_workspace(&head).as_deref() == Some(workspace_str.as_str())
        {
            return Ok(());
        }
    }
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

/// Structured query parsed from `/resume` or `morpheus sessions search`.
///
/// Supports `harness:<name>`, `project:<substr>`, `role:<name>`,
/// `agents:true|false`, `after:YYYY-MM-DD`, and `before:YYYY-MM-DD`, leaving
/// all remaining tokens as free text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSessionQuery {
    pub text: Option<String>,
    pub harness: Option<String>,
    pub project: Option<String>,
    pub role: Option<String>,
    pub include_children: Option<bool>,
    pub after_unix_ms: Option<u64>,
    pub before_unix_ms: Option<u64>,
}

fn parse_ymd_unix_ms(raw: &str, end_of_day: bool) -> Option<u64> {
    let raw = raw.trim();
    let mut parts = raw.split('-');
    let y_str = parts.next()?;
    let m_str = parts.next()?;
    let d_str = parts.next()?;
    if parts.next().is_some()
        || y_str.len() != 4
        || !(1..=2).contains(&m_str.len())
        || !(1..=2).contains(&d_str.len())
        || !y_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
        || !d_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i64 = y_str.parse().ok()?;
    let m: u32 = m_str.parse().ok()?;
    let d: u32 = d_str.parse().ok()?;
    // Keep malformed dates as ordinary search terms. Bound the year before
    // converting to Unix milliseconds so pasted integers cannot overflow.
    if !(1970..=9999).contains(&y) {
        return None;
    }
    let month_days = match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    if !(1..=month_days).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(if end_of_day { 86_399 } else { 0 })?;
    secs.checked_mul(1_000)?
        .checked_add(if end_of_day { 999 } else { 0 })
}

/// Parse a `since` filter value into a Unix millisecond cutoff: either an
/// absolute date (`YYYY-MM-DD`) or a relative duration (`60s`, `30m`, `24h`,
/// `7d`, `2w`) subtracted from `now_ms`.
///
/// UTF-8 safe: inspects `raw.chars().next_back()` and requires an ASCII unit
/// suffix before slicing, rejecting invalid dates, zero/overflowing counts,
/// and non-ASCII suffixes with `None` without ever panicking.
pub fn parse_since_unix_ms(raw: &str, now_ms: u64) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(ms) = parse_ymd_unix_ms(raw, false) {
        return Some(ms);
    }
    let unit = raw.chars().next_back()?;
    if !unit.is_ascii_alphabetic() {
        return None;
    }
    let digits = &raw[..raw.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let count: u64 = digits.parse().ok()?;
    if count == 0 {
        return None;
    }
    let unit_ms: u64 = match unit.to_ascii_lowercase() {
        's' => 1_000,
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        'w' => 7 * 86_400_000,
        _ => return None,
    };
    let delta = count.checked_mul(unit_ms)?;
    Some(now_ms.saturating_sub(delta))
}

impl ParsedSessionQuery {
    pub fn parse(raw: &str) -> Self {
        let mut parsed = Self::default();
        let mut free = Vec::new();
        for token in raw.split_whitespace() {
            if let Some((key, value)) = token.split_once(':') {
                let value = value.trim();
                if !value.is_empty() {
                    match key.to_ascii_lowercase().as_str() {
                        "harness" | "source" => {
                            parsed.harness = Some(value.to_ascii_lowercase());
                            continue;
                        }
                        "project" | "workspace" | "repo" => {
                            parsed.project = Some(value.to_ascii_lowercase());
                            continue;
                        }
                        "role" => {
                            parsed.role = Some(value.to_ascii_lowercase());
                            continue;
                        }
                        "agents" | "children" | "subagents" => {
                            match value.to_ascii_lowercase().as_str() {
                                "true" | "1" | "yes" | "on" => {
                                    parsed.include_children = Some(true);
                                    continue;
                                }
                                "false" | "0" | "no" | "off" => {
                                    parsed.include_children = Some(false);
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        "after" => {
                            if let Some(ms) = parse_ymd_unix_ms(value, false) {
                                parsed.after_unix_ms = Some(ms);
                                continue;
                            }
                        }
                        "since" => {
                            if let Some(ms) = parse_since_unix_ms(value, crate::now_unix_ms()) {
                                parsed.after_unix_ms = Some(ms);
                                continue;
                            }
                        }
                        "before" | "until" => {
                            if let Some(ms) = parse_ymd_unix_ms(value, true) {
                                parsed.before_unix_ms = Some(ms);
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
            }
            free.push(token);
        }
        if parsed.role.is_some() && parsed.include_children.is_none() {
            parsed.include_children = Some(true);
        }
        if !free.is_empty() {
            parsed.text = Some(free.join(" "));
        }
        parsed
    }

    pub fn matches_filters(&self, session: &ResumableSession) -> bool {
        if let Some(ref harness) = self.harness {
            if !session.source.matches_harness_filter(harness) {
                return false;
            }
        }
        if let Some(after) = self.after_unix_ms {
            if session.updated_unix_ms < after {
                return false;
            }
        }
        if let Some(before) = self.before_unix_ms {
            if session.updated_unix_ms > before {
                return false;
            }
        }
        if let Some(ref project) = self.project {
            let path_lower = session.path.to_string_lossy().to_ascii_lowercase();
            let label_lower = session.source_label.to_ascii_lowercase();
            let ws_matches = session
                .workspace
                .as_deref()
                .is_some_and(|ws| ws.to_ascii_lowercase().contains(project));
            if !path_lower.contains(project) && !label_lower.contains(project) && !ws_matches {
                return false;
            }
        }
        if let Some(ref role) = self.role {
            if let Some(explicit) = session.lineage.as_ref().and_then(|l| l.role.as_deref()) {
                return explicit.eq_ignore_ascii_case(role);
            }
            return delegated_tab_role(&session.id)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(role));
        }
        true
    }
}

/// One session the user can resume, from Morpheus or a foreign harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableSession {
    #[serde(default)]
    pub is_child: bool,
    pub id: String,
    pub source: SessionSource,
    pub source_label: String,
    pub title: String,
    /// Bounded, whitespace-collapsed text from the most recent user turns, so
    /// `/resume` can match on what was actually said late in the session, not
    /// only on the opening title.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub excerpt: String,
    pub path: PathBuf,
    pub updated_unix_ms: u64,
    pub turns: usize,
    /// Explicit parent-child lineage when recorded by Morpheus. Boxed so
    /// primary sessions (the common case) pay one pointer instead of six
    /// inline `Option<String>`s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<Box<SessionLineageRecord>>,
    /// Canonical or recorded workspace path attributed to this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Cleaned first user prompt (wrappers stripped).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub opening_prompt: String,
    /// Cleaned most recent user prompt (wrappers stripped).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub latest_prompt: String,
    /// Count of verified Marks (`MarkRecorded` with `mark_state == "Marked"`)
    /// recorded in the companion Morpheus sight ledger.
    #[serde(default)]
    pub verified_marks: u32,
}

fn transcript_for_log(path: &Path) -> Option<PathBuf> {
    Some(
        path.parent()?
            .parent()?
            .join("transcripts")
            .join(path.file_name()?),
    )
}

impl ResumableSession {
    /// Resolve only an id owned by the receiving ACP harness. Agy discovery
    /// uses the conversation directory, Reasonix the file stem (including
    /// the optional .events suffix). For a tab, a later unbound turn makes
    /// any earlier binding stale, so only trust the final reply.
    pub fn acp_session_id<'a>(
        &'a self,
        harness: &str,
        last: Option<&'a PreviewMessage>,
    ) -> Option<&'a str> {
        let id = match self.source {
            SessionSource::Agy if harness == "agy" => &self.id,
            SessionSource::Reasonix if harness == "reasonix" => {
                self.id.strip_suffix(".events").unwrap_or(&self.id)
            }
            SessionSource::MorpheusTab => {
                let last = last?;
                if last.role != PreviewRole::Assistant || last.label.as_deref() != Some(harness) {
                    return None;
                }
                last.acp_session_id.as_deref()?
            }
            _ => return None,
        };
        (!id.trim().is_empty()).then_some(id)
    }

    pub fn search_path(&self) -> PathBuf {
        self.source.search_path(&self.path).into_owned()
    }

    /// Stable label such as `morpheus/main` or `claude/abc123`.
    pub fn full_label(&self) -> String {
        format!("{}/{}", self.source.prefix(), self.source_label)
    }
}

/// Semantic filter applied before a result limit is enforced.
#[derive(Debug, Clone, Default)]
pub struct SessionSearchQuery {
    /// Case-insensitive text matched against label, title, excerpt and the
    /// session body. `None` or blank returns every semantically eligible row.
    pub text: Option<String>,
    /// Keep delegated child sessions in the result set.
    pub include_children: bool,
    /// Restrict to one harness prefix (`morpheus`, `claude`, `codex`, ...).
    pub harness: Option<String>,
}

/// Why a session walk stopped before exhausting every candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSearchStop {
    /// The requested result limit was reached with candidates still unseen.
    Limit,
    /// A caller-supplied cancellation flag was set.
    Cancelled,
}

impl SessionSearchStop {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Limit => "limit",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Outcome of a semantic session search.
///
/// `sessions` is always ordered newest first. A caller must treat
/// [`SessionSearchReport::complete`] as the authority: a limited result set or
/// an unreadable candidate means unseen matches may exist.
#[derive(Debug, Clone, Default)]
pub struct SessionSearchReport {
    pub sessions: Vec<ResumableSession>,
    /// Effective scope after combining structured terms with caller options.
    pub include_children: bool,
    /// Candidates examined (including rows rejected by a filter).
    pub scanned: usize,
    pub stop: Option<SessionSearchStop>,
    /// Candidate files that existed in the index but could not be read.
    pub read_errors: usize,
}

impl SessionSearchReport {
    /// True only when every candidate was examined without an unreadable file.
    pub fn complete(&self) -> bool {
        self.stop.is_none() && self.read_errors == 0
    }

    /// Machine-readable reason when [`Self::complete`] is false.
    pub fn stop_reason(&self) -> Option<&'static str> {
        self.stop
            .map(SessionSearchStop::as_str)
            .or_else(|| (self.read_errors > 0).then_some("read_error"))
    }
}

/// Result of resolving a session id, full label or unique prefix.
#[derive(Debug, Clone)]
pub enum SessionResolution {
    Found(ResumableSession),
    NotFound,
    Ambiguous {
        matches: usize,
        exact: bool,
    },
    /// The matching file disappeared or could not be read.
    Unreadable(PathBuf),
}

/// Search resume-able sessions under the current user's home directory.
///
/// Discovery stays metadata-only and incremental: candidates are walked newest
/// first and the result limit is enforced *after* child, harness and content
/// filtering. A limited or partially unreadable walk reports itself via
/// [`SessionSearchReport::complete`] instead of implying a complete answer.
pub fn search_resumable_sessions(
    workspace_dir: &Path,
    host: &str,
    query: &SessionSearchQuery,
    limit: usize,
    cancel: &AtomicBool,
) -> SessionSearchReport {
    search_resumable_sessions_in(
        workspace_dir,
        host,
        home_dir().as_deref(),
        query,
        limit,
        cancel,
    )
}

/// [`search_resumable_sessions`] with an explicit home directory. Callers that
/// own an isolated store (tests, sandboxes, alternate profiles) must not depend
/// on the process-wide `HOME`.
pub fn search_resumable_sessions_with_home(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
    query: &SessionSearchQuery,
    limit: usize,
    cancel: &AtomicBool,
) -> SessionSearchReport {
    search_resumable_sessions_in(workspace_dir, host, home, query, limit, cancel)
}

fn search_resumable_sessions_in(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
    query: &SessionSearchQuery,
    limit: usize,
    cancel: &AtomicBool,
) -> SessionSearchReport {
    let parsed = query
        .text
        .as_deref()
        .map(ParsedSessionQuery::parse)
        .unwrap_or_default();
    let include_children = parsed.include_children.unwrap_or(query.include_children);
    let mut report = SessionSearchReport {
        include_children,
        ..Default::default()
    };
    if limit == 0 {
        report.stop = Some(SessionSearchStop::Limit);
        return report;
    }
    let needle = parsed
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_ascii_lowercase);
    let needle_tokens = needle.as_deref().map(search_tokens);
    let harness_filter = query
        .harness
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| parsed.harness.clone());

    let candidates = collect_candidates(workspace_dir, host, home);
    let total = candidates.len();
    for (index, candidate) in candidates.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            report.stop = Some(SessionSearchStop::Cancelled);
            break;
        }
        report.scanned += 1;
        if let Some(ref harness) = harness_filter {
            if !candidate.source.matches_harness_filter(harness) {
                continue;
            }
        }
        if let Some(after) = parsed.after_unix_ms {
            if candidate.updated_unix_ms < after {
                continue;
            }
        }
        if let Some(before) = parsed.before_unix_ms {
            if candidate.updated_unix_ms > before {
                continue;
            }
        }
        // Path/name-shaped children are known without opening the file. This
        // keeps a store full of delegated sidechains from dominating a default
        // primary listing or search.
        if !include_children && candidate.is_definitely_child() {
            continue;
        }
        // When a text query is active, stream-search the candidate body BEFORE
        // building its title/excerpt so non-matching files are scanned in one
        // bounded pass instead of opened twice for head + tail + body.
        if let Some(ref tokens) = needle_tokens {
            let label_lower = candidate.full_label().to_ascii_lowercase();
            let remaining_query: Vec<&str> = tokens
                .iter()
                .map(String::as_str)
                .filter(|token| !label_lower.contains(token))
                .collect();
            if !remaining_query.is_empty() {
                let content = search_session_content(
                    &candidate.source.search_path(&candidate.path),
                    &remaining_query.join(" "),
                    cancel,
                );
                if content.cancelled {
                    report.stop = Some(SessionSearchStop::Cancelled);
                    break;
                }
                if content.read_error {
                    report.read_errors += 1;
                    continue;
                }
                if !content.matched {
                    continue;
                }
            }
        }
        let Some(session) = candidate.into_resumable() else {
            report.read_errors += 1;
            continue;
        };
        if !include_children && session.is_child {
            continue;
        }
        if !parsed.matches_filters(&session) {
            continue;
        }
        report.sessions.push(session);
        if report.sessions.len() >= limit {
            if index + 1 < total {
                report.stop = Some(SessionSearchStop::Limit);
            }
            break;
        }
    }
    report
}

/// Resolve one session by exact id/full label, then by unique prefix.
///
/// Resolution reads candidate metadata only and never depends on recency or on
/// a result limit. Content is opened only for the winning candidate.
pub fn resolve_resumable_session(
    workspace_dir: &Path,
    host: &str,
    target: &str,
) -> SessionResolution {
    resolve_resumable_session_in(workspace_dir, host, home_dir().as_deref(), target)
}

fn resolve_resumable_session_in(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
    target: &str,
) -> SessionResolution {
    let target = target.trim();
    let mut exact = Vec::new();
    let mut prefix = Vec::new();
    for candidate in collect_candidates(workspace_dir, host, home) {
        if candidate.matches_exact(target) {
            exact.push(candidate);
        } else if candidate.matches_prefix(target) {
            prefix.push(candidate);
        }
    }
    let exact_hit = !exact.is_empty();
    let matches = if exact_hit { exact } else { prefix };
    let mut iter = matches.into_iter();
    match (iter.next(), iter.len()) {
        (None, _) => SessionResolution::NotFound,
        (Some(candidate), 0) => {
            let path = candidate.path.clone();
            match candidate.into_resumable() {
                Some(session) => SessionResolution::Found(session),
                None => SessionResolution::Unreadable(path),
            }
        }
        (Some(_), rest) => SessionResolution::Ambiguous {
            matches: rest + 1,
            exact: exact_hit,
        },
    }
}

/// True when a session row matches a lowercased text query in its searchable
/// metadata. Multi-word queries are matched token-by-token (every token must
/// appear somewhere), so "albatross protocol" finds a row whose title contains
/// the words in a different order or with intervening text. The body is
/// searched separately by [`search_session_content`].
pub fn session_metadata_matches(session: &ResumableSession, needle_lower: &str) -> bool {
    let haystack = session_search_text(session).to_ascii_lowercase();
    search_tokens(needle_lower)
        .iter()
        .all(|token| haystack.contains(token))
}

/// Split a query into lowercase search tokens. Quoted text keeps its quote
/// characters, which is what makes an escaped-JSON search distinguishable from
/// the raw serialized row.
fn search_tokens(needle: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    needle
        .split_whitespace()
        .filter_map(|token| {
            let token = token.to_ascii_lowercase();
            if token.is_empty() || !seen.insert(token.clone()) {
                None
            } else {
                Some(token)
            }
        })
        .collect()
}

/// Fast byte-slice substring check. Uses `iter().position()` on the first byte
/// so both debug and release builds skip non-matching spans quickly with zero
/// heap allocation.
fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if haystack.len() < needle.len() {
        return false;
    }
    let limit = haystack.len() - rest.len();
    let mut i = 0;
    while i < limit {
        let Some(offset) = haystack[i..limit].iter().position(|&b| b == first) else {
            return false;
        };
        let pos = i + offset;
        if &haystack[pos + 1..pos + 1 + rest.len()] == rest {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// True when a JSONL line could possibly produce a non-`None` [`user_text`]
/// result for `source`. Used to skip `serde_json::Value` DOM parsing on
/// assistant/tool/reasoning lines during head and tail scans.
fn line_might_have_user_text(line: &[u8], source: &SessionSource) -> bool {
    if bytes_contain(line, b"\\u") {
        return true;
    }
    match source {
        SessionSource::MorpheusTab
        | SessionSource::Claude
        | SessionSource::Reasonix
        | SessionSource::Qwen => bytes_contain(line, b"\"user\""),
        SessionSource::Pi | SessionSource::Omp => {
            bytes_contain(line, b"\"user\"") && bytes_contain(line, b"\"message\"")
        }
        SessionSource::Codex => {
            bytes_contain(line, b"\"user\"") && bytes_contain(line, b"\"response_item\"")
        }
        SessionSource::Agy => bytes_contain(line, b"\"USER_INPUT\""),
    }
}

/// True when a JSONL line could affect [`scan_session_head`] (child lineage,
/// workspace attribution, user title/turn count, or Morpheus ledger preview).
fn line_might_be_relevant_head(line: &[u8], source: &SessionSource) -> bool {
    match source {
        // Morpheus logs are small and need `morpheus_preview` for non-user rows.
        SessionSource::MorpheusTab => true,
        SessionSource::Codex => {
            line_might_have_user_text(line, source) || bytes_contain(line, b"\"session_meta\"")
        }
        SessionSource::Claude => {
            line_might_have_user_text(line, source)
                || bytes_contain(line, b"\"isSidechain\"")
                || bytes_contain(line, b"\"cwd\"")
        }
        SessionSource::Pi | SessionSource::Omp => {
            line_might_have_user_text(line, source)
                || bytes_contain(line, b"\"session\"")
                || bytes_contain(line, b"\"cwd\"")
        }
        SessionSource::Reasonix | SessionSource::Qwen => {
            line_might_have_user_text(line, source)
                || bytes_contain(line, b"\"cwd\"")
                || bytes_contain(line, b"\"workspace\"")
        }
        SessionSource::Agy => line_might_have_user_text(line, source),
    }
}

/// True when a search token contains any byte that JSON string serialization
/// may escape without `\uXXXX` (quotes, backslashes, slashes, control chars).
fn token_can_be_json_escaped(token: &[u8]) -> bool {
    token.iter().any(|&b| {
        matches!(b, b'"' | b'\\' | b'/' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c) || b >= 0x80
    })
}

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in &bytes[..4] {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    Some(val)
}

/// Decode JSON escape sequences in `src` directly into `out` (ASCII-lowercased)
/// without building a `serde_json::Value` DOM tree.
fn unescape_json_into_lower(src: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(src.len());
    let mut i = 0;
    let len = src.len();
    while i < len {
        let b = src[i];
        if b == b'\\' && i + 1 < len {
            match src[i + 1] {
                b'"' => {
                    out.push(b'"');
                    i += 2;
                    continue;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                    continue;
                }
                b'/' => {
                    out.push(b'/');
                    i += 2;
                    continue;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                    continue;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                    continue;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                    continue;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                    continue;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                    continue;
                }
                b'u' if i + 6 <= len => {
                    if let Some(code) = parse_hex4(&src[i + 2..i + 6]) {
                        let (ch_opt, advance) = if (0xD800..=0xDBFF).contains(&code)
                            && i + 12 <= len
                            && src[i + 6] == b'\\'
                            && src[i + 7] == b'u'
                        {
                            if let Some(low) = parse_hex4(&src[i + 8..i + 12]) {
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let cp = 0x10000
                                        + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                    (char::from_u32(cp), 12)
                                } else {
                                    (None, 6)
                                }
                            } else {
                                (None, 6)
                            }
                        } else {
                            (char::from_u32(code as u32), 6)
                        };
                        if let Some(ch) = ch_opt {
                            let mut utf8 = [0u8; 4];
                            let s = ch.encode_utf8(&mut utf8);
                            for byte in s.as_bytes() {
                                out.push(byte.to_ascii_lowercase());
                            }
                            i += advance;
                            continue;
                        }
                    }
                }
                _ => {}
            }
        }
        out.push(b.to_ascii_lowercase());
        i += 1;
    }
}

/// The human-readable metadata both the CLI and TUI match against.
pub fn session_search_text(session: &ResumableSession) -> String {
    format!(
        "{} {} {}",
        session.full_label(),
        session.title,
        session.excerpt
    )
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
    stream_resumable_sessions(workspace_dir, host, home_dir().as_deref(), None, on_session);
}

/// [`discover_resumable_sessions_streaming`] with an explicit home directory,
/// for isolated stores that must not depend on the process-wide `HOME`.
pub fn discover_resumable_sessions_streaming_with_home<F>(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
    on_session: F,
) where
    F: FnMut(ResumableSession) -> bool,
{
    stream_resumable_sessions(workspace_dir, host, home, None, on_session);
}

/// Like [`discover_resumable_sessions_streaming`], but reuses entries from
/// `cached` whenever a session file's path and `updated_unix_ms` match,
/// avoiding thousands of redundant file opens and JSON parses on startup.
pub fn discover_resumable_sessions_streaming_with_cache<F>(
    workspace_dir: &Path,
    host: &str,
    cached: &HashMap<PathBuf, ResumableSession>,
    on_session: F,
) where
    F: FnMut(ResumableSession) -> bool,
{
    stream_resumable_sessions(
        workspace_dir,
        host,
        home_dir().as_deref(),
        Some(cached),
        on_session,
    );
}

/// Like [`discover_resumable_sessions_streaming_with_cache`], with an explicit
/// home directory for hermetic/isolated stores.
pub fn discover_resumable_sessions_streaming_with_home_and_cache<F>(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
    cached: &HashMap<PathBuf, ResumableSession>,
    on_session: F,
) where
    F: FnMut(ResumableSession) -> bool,
{
    stream_resumable_sessions(workspace_dir, host, home, Some(cached), on_session);
}

/// [`discover_resumable_sessions_streaming`] with an explicit home directory.
fn stream_resumable_sessions<F>(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
    cached: Option<&HashMap<PathBuf, ResumableSession>>,
    mut on_session: F,
) where
    F: FnMut(ResumableSession) -> bool,
{
    for candidate in collect_candidates(workspace_dir, host, home) {
        let session = if let Some(hit) =
            cached
                .and_then(|map| map.get(&candidate.path))
                .filter(|prev| {
                    prev.updated_unix_ms == candidate.updated_unix_ms
                    && prev.source == candidate.source
                    // A row cached before lineage detection improved may claim
                    // a delegated tab is primary. Rescan whenever the path
                    // itself now proves it is a child.
                    && (!candidate.is_definitely_child() || prev.is_child)
                }) {
            hit.clone()
        } else {
            let Some(session) = candidate.into_resumable() else {
                continue;
            };
            session
        };
        if !on_session(session) {
            break;
        }
    }
}

/// Testable form of the streaming walk with an explicit home.
#[cfg(test)]
fn discover_resumable_sessions_in(
    workspace_dir: &Path,
    host: &str,
    home: &Path,
) -> Vec<ResumableSession> {
    let mut sessions = Vec::new();
    stream_resumable_sessions(workspace_dir, host, Some(home), None, |session| {
        sessions.push(session);
        true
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
    /// Stable full label (`source/name`) from metadata alone.
    fn full_label(&self) -> String {
        format!("{}/{}", self.source.prefix(), self.label)
    }

    fn matches_exact(&self, target: &str) -> bool {
        self.label == target || self.full_label() == target
    }

    fn matches_prefix(&self, target: &str) -> bool {
        self.label.starts_with(target) || self.full_label().starts_with(target)
    }

    /// Child lineage that is knowable from the path or tab name alone. Used to
    /// reject delegated rows before opening their files.
    fn is_definitely_child(&self) -> bool {
        match self.source {
            SessionSource::MorpheusTab => is_delegated_tab_name(&self.label),
            SessionSource::Claude => self
                .path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "subagents"),
            // Codex stores subagent threads under a `subagents/` directory in
            // some builds even though the parent store is `sessions/`.
            SessionSource::Codex => self
                .path
                .components()
                .any(|part| part.as_os_str() == "subagents"),
            _ => false,
        }
    }

    /// Phase C: read only the head of the file to build a picker row.
    fn into_resumable(self) -> Option<ResumableSession> {
        // A Morpheus tab can have a ledger, a visual transcript, or both. New
        // tabs get the ledger first, but discovery must still find a tab whose
        // only durable artifact is its transcript (for example after a ledger
        // rotation or a crash between the two writes).
        let (
            title,
            turns,
            excerpt,
            opening_prompt,
            latest_prompt,
            workspace,
            verified_marks,
            is_child,
            lineage,
        ) = match self.source {
            SessionSource::MorpheusTab => {
                let transcript = transcript_for_log(&self.path).filter(|p| p.is_file());
                let ledger_exists = self.path.is_file();
                if transcript.is_none() && !ledger_exists {
                    return None;
                }
                let verified_marks = if ledger_exists {
                    count_verified_marks_in_ledger(&self.path)
                } else {
                    0
                };
                if let Some(transcript_path) = transcript {
                    let mut t_scan = scan_session_head(&transcript_path, &self.source)?;
                    let tail =
                        scan_tail_detail(&transcript_path, &self.source, Some(&mut t_scan.lineage));
                    let excerpt = tail.excerpt;
                    let opening_raw = t_scan.first_user.as_deref();
                    let latest_raw = tail.latest_user.as_deref().or(t_scan.last_user.as_deref());
                    let opening_clean = opening_raw
                        .map(clean_prompt_for_metadata)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_default();
                    let latest_clean = latest_raw
                        .map(clean_prompt_for_metadata)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_default();
                    let title = if !opening_clean.is_empty() || !latest_clean.is_empty() {
                        build_clean_title(
                            (!opening_clean.is_empty()).then_some(opening_clean.as_str()),
                            (!latest_clean.is_empty()).then_some(latest_clean.as_str()),
                        )
                    } else if !excerpt.is_empty() {
                        truncate_chars(&excerpt, MAX_TITLE_CHARS)
                    } else if ledger_exists {
                        scan_session_head(&self.path, &self.source)
                            .and_then(|l| l.morpheus_preview)
                            .unwrap_or_else(|| "no ledger rows yet".to_string())
                    } else {
                        "no ledger rows yet".to_string()
                    };
                    let turns = if t_scan.rows > 0 {
                        t_scan.rows
                    } else if ledger_exists {
                        scan_session_head(&self.path, &self.source)
                            .map(|l| l.rows)
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    let is_child =
                        t_scan.lineage.is_some() || t_scan.child || self.is_definitely_child();
                    (
                        title,
                        turns,
                        excerpt,
                        opening_clean,
                        latest_clean,
                        t_scan.workspace,
                        verified_marks,
                        is_child,
                        t_scan.lineage,
                    )
                } else {
                    let scan = scan_session_head(&self.path, &self.source)?;
                    let title = scan
                        .morpheus_preview
                        .unwrap_or_else(|| "no ledger rows yet".to_string());
                    let is_child =
                        scan.lineage.is_some() || scan.child || self.is_definitely_child();
                    (
                        title,
                        scan.rows,
                        String::new(),
                        String::new(),
                        String::new(),
                        scan.workspace,
                        verified_marks.max(scan.verified_marks),
                        is_child,
                        scan.lineage,
                    )
                }
            }
            _ => {
                if !self.path.is_file() {
                    return None;
                }
                let scan = scan_session_head(&self.path, &self.source)?;
                let tail = scan_tail_detail(&self.path, &self.source, None);
                let excerpt = tail.excerpt;
                let opening_clean = scan
                    .first_user
                    .as_deref()
                    .map(clean_prompt_for_metadata)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();
                let latest_clean = tail
                    .latest_user
                    .as_deref()
                    .or(scan.last_user.as_deref())
                    .map(clean_prompt_for_metadata)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();
                let title = if scan.first_user.is_none() && scan.last_user.is_none() {
                    match excerpt.is_empty() {
                        true => format!("{} (no user messages)", self.label),
                        false => excerpt.clone(),
                    }
                } else {
                    build_clean_title(
                        (!opening_clean.is_empty()).then_some(opening_clean.as_str()),
                        (!latest_clean.is_empty()).then_some(latest_clean.as_str()),
                    )
                };
                let is_child = scan.lineage.is_some() || scan.child || self.is_definitely_child();
                (
                    title,
                    scan.user_turns,
                    excerpt,
                    opening_clean,
                    latest_clean,
                    scan.workspace,
                    0,
                    is_child,
                    scan.lineage,
                )
            }
        };
        Some(ResumableSession {
            is_child,
            id: self.label.clone(),
            source: self.source,
            source_label: self.label,
            title,
            excerpt,
            path: self.path,
            updated_unix_ms: self.updated_unix_ms,
            turns,
            lineage: lineage.map(Box::new),
            workspace,
            opening_prompt,
            latest_prompt,
            verified_marks,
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
            .then_with(|| a.source.prefix().cmp(b.source.prefix()))
            .then_with(|| a.label.cmp(&b.label))
    });
    candidates
}

fn file_if_regular_mtime_ms(path: &Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    Some(mtime)
}

/// Delegated Morpheus tabs are named `<parent>-<role>` (sometimes with an
/// optional step/index suffix, e.g. `main-implementer-02`, `main-reviewer-1`,
/// `main-verifier-s1`, `main-implementer-step1`). `/fork` deliberately
/// produces user-owned tabs (`<parent>-fork-*`), and a user-owned tab may also
/// start with a role word (`reviewer-notes`, `verifier-ui-design`). Only a
/// role segment that follows a non-empty parent is a delegated suffix.
fn is_delegated_tab_name(label: &str) -> bool {
    delegated_tab_role(label).is_some()
}

fn delegated_tab_role(label: &str) -> Option<&str> {
    let (prefix, last) = label.rsplit_once('-')?;
    let (parent, role) = if is_step_suffix(last) {
        prefix.rsplit_once('-')?
    } else {
        (prefix, last)
    };
    (!parent.is_empty() && matches!(role, "implementer" | "reviewer" | "verifier")).then_some(role)
}

/// A trailing step/index segment on a delegated tab: `1`, `02`, `s1`,
/// `step1`. Anything else means the role was not the delegation suffix.
fn is_step_suffix(segment: &str) -> bool {
    match segment
        .strip_prefix("step")
        .or_else(|| segment.strip_prefix('s'))
    {
        Some(digits) => !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()),
        None => !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()),
    }
}

/// Recognise a delegated-worker preamble from any harness. Foreign subagents
/// do not carry an `isSidechain` flag on every dialect, but their first user
/// turn begins with the role preamble Morpheus (or the harness) injected.
///
/// The marker must frame the *start* of the turn. A primary conversation that
/// merely quotes the phrase (for example `what does 'you are a subagent'
/// mean?`) is not delegated.
fn is_delegated_preamble(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    [
        "[morpheus implementer]",
        "[morpheus reviewer]",
        "[morpheus verifier]",
        "you are the morpheus implementer",
        "you are the morpheus reviewer",
        "you are the morpheus verifier",
        "you are a subagent",
        "you are a delegated worker",
        "you are the delegated worker",
        "delegated worker task",
    ]
    .iter()
    .any(|marker| lower.starts_with(marker))
}

/// `<workspace>/logs/<host>-<tab>.jsonl` -> one candidate per tab.
///
/// The visual transcript under `<workspace>/transcripts/` is authoritative for
/// recency: a tab can be missing its ledger (or the ledger can be older than
/// the conversation), yet its transcript is what the user actually saw.
fn collect_morpheus_candidates(
    workspace_dir: &Path,
    host: &str,
    seen: &mut HashSet<PathBuf>,
    candidates: &mut Vec<SessionCandidate>,
) {
    let logs = workspace_dir.join("logs");
    let transcripts = workspace_dir.join("transcripts");
    let prefix = format!("{host}-");
    if let Ok(entries) = std::fs::read_dir(&logs) {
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
            if tab.is_empty() {
                continue;
            }
            let Some(updated_unix_ms) = file_if_regular_mtime_ms(&path) else {
                continue;
            };
            if !seen.insert(path.clone()) {
                continue;
            }
            let transcript = transcripts.join(name);
            candidates.push(SessionCandidate {
                updated_unix_ms: updated_unix_ms
                    .max(file_if_regular_mtime_ms(&transcript).unwrap_or_default()),
                path,
                source: SessionSource::MorpheusTab,
                label: tab,
            });
        }
    }
    // Transcript-only tabs: the ledger path stays the stable session path (so
    // handoff/replay helpers can derive the transcript from it), even though
    // the file does not exist yet.
    let Ok(entries) = std::fs::read_dir(&transcripts) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(stripped) = name.strip_prefix(&prefix) else {
            continue;
        };
        let Some(tab) = stripped.strip_suffix(".jsonl").map(str::to_string) else {
            continue;
        };
        if tab.is_empty() {
            continue;
        }
        // Paired transcripts already contributed their mtime in the ledger walk.
        let ledger = logs.join(&name);
        if seen.contains(&ledger) {
            continue;
        }
        let Some(updated_unix_ms) = file_if_regular_mtime_ms(&entry.path()) else {
            continue;
        };
        seen.insert(ledger.clone());
        candidates.push(SessionCandidate {
            updated_unix_ms,
            path: ledger,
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
        (
            SessionSource::Omp,
            home.join(".omp").join("agent").join("sessions"),
            3,
        ),
        (
            SessionSource::Claude,
            home.join(".claude").join("projects"),
            3,
        ),
        (
            SessionSource::Codex,
            home.join(".codex").join("sessions"),
            4,
        ),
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
        // qwen-code stores one `chats/<uuid>.jsonl` per conversation under
        // `~/.qwen/projects/<project-slug>/`.
        (SessionSource::Qwen, home.join(".qwen").join("projects"), 3),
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
        let Some(updated_unix_ms) = file_if_regular_mtime_ms(&path) else {
            continue;
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        candidates.push(SessionCandidate {
            updated_unix_ms,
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
    child: bool,
    rows: usize,
    user_turns: usize,
    first_user: Option<String>,
    last_user: Option<String>,
    morpheus_preview: Option<String>,
    lineage: Option<SessionLineageRecord>,
    workspace: Option<String>,
    verified_marks: u32,
}

fn extract_agy_workspace(raw: &str) -> Option<String> {
    // Look for `Command Working Directory: /path/...` first (most specific),
    // then `Active Workspaces:` followed by `- /path/...`.
    let mut in_active_workspaces = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command Working Directory:") {
            let dir = rest.trim();
            if !dir.is_empty() {
                return Some(dir.to_string());
            }
        }
        if trimmed == "Active Workspaces:" {
            in_active_workspaces = true;
            continue;
        }
        if in_active_workspaces {
            if let Some(rest) = trimmed.strip_prefix("- ") {
                let dir = rest.trim();
                if !dir.is_empty() {
                    return Some(dir.to_string());
                }
            } else if !trimmed.is_empty() {
                in_active_workspaces = false;
            }
        }
    }
    None
}

fn extract_workspace_from_row(value: &Value, source: &SessionSource) -> Option<String> {
    let raw = match source {
        SessionSource::MorpheusTab => {
            if value.get("kind").and_then(Value::as_str) == Some("session_meta") {
                value.get("workspace").and_then(Value::as_str)
            } else {
                None
            }
        }
        SessionSource::Codex => {
            if value.get("type").and_then(Value::as_str) == Some("session_meta") {
                value.pointer("/payload/cwd").and_then(Value::as_str)
            } else {
                None
            }
        }
        SessionSource::Claude => value.get("cwd").and_then(Value::as_str),
        SessionSource::Pi | SessionSource::Omp => {
            if value.get("type").and_then(Value::as_str) == Some("session") {
                value.get("cwd").and_then(Value::as_str)
            } else {
                None
            }
        }
        SessionSource::Agy => {
            if value.get("type").and_then(Value::as_str) == Some("USER_INPUT") {
                return value
                    .get("content")
                    .and_then(Value::as_str)
                    .and_then(extract_agy_workspace);
            }
            None
        }
        SessionSource::Reasonix | SessionSource::Qwen => value
            .get("cwd")
            .or_else(|| value.get("workspace"))
            .or_else(|| value.pointer("/payload/cwd"))
            .and_then(Value::as_str),
    };
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn count_verified_marks_in_ledger(path: &Path) -> u32 {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    let mut reader = BufReader::with_capacity(32 * 1024, file);
    let mut raw = Vec::with_capacity(1024);
    let mut count = 0u32;
    loop {
        raw.clear();
        let Ok(n) = reader.read_until(b'\n', &mut raw) else {
            break;
        };
        if n == 0 {
            break;
        }
        if !bytes_contain(&raw, b"\"MarkRecorded\"") || !bytes_contain(&raw, b"\"Marked\"") {
            continue;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
            if value.get("kind").and_then(Value::as_str) == Some("MarkRecorded")
                && value.get("mark_state").and_then(Value::as_str) == Some("Marked")
            {
                count = count.saturating_add(1);
            }
        }
    }
    count
}

/// Read the head of a session file to build the picker row: parse up to
/// [`HEAD_PREVIEW_BYTES`] of records, skipping any single record larger than
/// [`HEAD_MAX_RECORD_BYTES`] instead of letting it consume the whole window.
/// Bounded by [`HEAD_MAX_RAW_BYTES`] of raw reads and tolerant of mid-UTF-8
/// truncation at the cap.
fn scan_session_head(path: &Path, source: &SessionSource) -> Option<HeadScan> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file).take(HEAD_MAX_RAW_BYTES);
    let mut record = Vec::new();
    let mut budget = HEAD_PREVIEW_BYTES;
    let mut scan = HeadScan::default();
    let mut first_line = true;
    loop {
        record.clear();
        let read = reader.read_until(b'\n', &mut record).ok()?;
        if read == 0 {
            break;
        }
        let raw_line = record.trim_ascii();
        let is_first = first_line;
        first_line = false;
        // Codex embeds instructions in session_meta. It often exceeds the
        // ordinary preview record limit even for a brand new session.
        if is_first
            && *source == SessionSource::Codex
            && raw_line.len() as u64 > HEAD_MAX_RECORD_BYTES
            && bytes_contain(raw_line, b"\"session_meta\"")
        {
            if let Ok(value) = serde_json::from_slice::<Value>(raw_line) {
                scan.child |= value["type"] == "session_meta"
                    && value
                        .pointer("/payload/source/subagent")
                        .is_some_and(|v| !v.is_null());
                if scan.workspace.is_none() {
                    scan.workspace = extract_workspace_from_row(&value, source);
                }
            }
        }
        // Antigravity USER_INPUT lines may exceed HEAD_MAX_RECORD_BYTES when
        // carrying system metadata; still extract workspace if not yet found.
        if scan.workspace.is_none()
            && *source == SessionSource::Agy
            && raw_line.len() as u64 > HEAD_MAX_RECORD_BYTES
            && bytes_contain(raw_line, b"\"USER_INPUT\"")
        {
            if let Ok(value) = serde_json::from_slice::<Value>(raw_line) {
                scan.workspace = extract_workspace_from_row(&value, source);
            }
        }
        if raw_line.is_empty() {
            continue;
        }
        // One oversized record is noise (session metadata, tool blobs), not the
        // end of the conversation.
        if raw_line.len() as u64 > HEAD_MAX_RECORD_BYTES {
            continue;
        }
        if raw_line.len() as u64 > budget {
            break;
        }
        budget -= raw_line.len() as u64;
        if !line_might_be_relevant_head(raw_line, source) {
            continue;
        }
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if scan.workspace.is_none() {
            scan.workspace = extract_workspace_from_row(&value, source);
        }
        scan.rows += 1;
        // Sidechain/subagent flags can appear after the opening row in some
        // dialects, so inspect every row inside the bounded head window.
        match source {
            SessionSource::Codex => {
                scan.child |= value["type"] == "session_meta"
                    && value
                        .pointer("/payload/source/subagent")
                        .is_some_and(|v| !v.is_null());
            }
            SessionSource::Claude => scan.child |= value["isSidechain"] == true,
            _ => {}
        }
        match source {
            SessionSource::MorpheusTab => {
                let kind = value.get("kind").and_then(Value::as_str);
                if kind == Some("session_lineage") {
                    if let Ok(lineage) = serde_json::from_value::<SessionLineageRecord>(value) {
                        if lineage.has_parent() {
                            scan.lineage = Some(lineage);
                        }
                    }
                    // Metadata header, not a user/assistant turn.
                    scan.rows = scan.rows.saturating_sub(1);
                    continue;
                }
                if kind == Some("session_meta") {
                    // Metadata header, not a user/assistant turn.
                    scan.rows = scan.rows.saturating_sub(1);
                    continue;
                }
                if kind == Some("MarkRecorded")
                    && value.get("mark_state").and_then(Value::as_str) == Some("Marked")
                {
                    scan.verified_marks = scan.verified_marks.saturating_add(1);
                }
                if value["role"] == "user" {
                    if let Some(text) = value["text"].as_str() {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            // Only the first user turn can be a delegated preamble;
                            // later turns are ordinary conversation.
                            if scan.user_turns == 0 {
                                scan.child |= is_delegated_preamble(trimmed);
                            }
                            scan.user_turns += 1;
                            if scan.first_user.is_none() {
                                scan.first_user = Some(trimmed.to_string());
                            }
                            scan.last_user = Some(trimmed.to_string());
                        }
                    }
                }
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
                // Delegated workers carry a role preamble at the start of their
                // first user turn in every harness. Later turns never decide
                // lineage: a primary conversation may quote the phrase.
                if scan.user_turns == 1 {
                    scan.child |= is_delegated_preamble(text);
                }
                if scan.first_user.is_none() {
                    scan.first_user = Some(text.to_string());
                }
                scan.last_user = Some(text.to_string());
            }
        }
    }
    Some(scan)
}

/// Outcome of a full-content session search.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContentSearch {
    /// The needle appeared somewhere in the file.
    pub matched: bool,
    /// Raw bytes read before the answer became decisive.
    pub scanned_bytes: u64,
    /// True when EOF or a match settled the question. Cancellation and I/O
    /// errors leave this false, so a caller never reports a partial scan as a
    /// complete absence.
    pub complete: bool,
    pub cancelled: bool,
    pub read_error: bool,
}

/// Case-insensitive, dialect-blind content search across an entire session
/// file.
///
/// A query is split into whitespace tokens; every token must appear somewhere
/// in the file, not necessarily next to its neighbours. This covers terms
/// spoken in different messages (a user prompt and a later assistant reply).
/// Each line is searched once as raw UTF-8 and, when needed, once more after
/// JSON decoding so escaped text (`\"`, `\n`, `\\`) is matchable exactly as the
/// user typed it.
///
/// `cancel` is polled before every read so a closing picker or a superseded
/// query stops promptly. There is no fixed-byte cutoff: the middle and end of a
/// large conversation are as reachable as its opening.
pub fn search_session_content(path: &Path, needle: &str, cancel: &AtomicBool) -> ContentSearch {
    let tokens = search_tokens(needle);
    if tokens.is_empty() {
        return ContentSearch {
            complete: true,
            ..ContentSearch::default()
        };
    }
    let mut outcome = ContentSearch::default();
    let Ok(mut file) = File::open(path) else {
        outcome.read_error = true;
        return outcome;
    };
    let max_token_len = tokens.iter().map(String::len).max().unwrap_or(0);
    let overlap = max_token_len
        .saturating_mul(6)
        .clamp(16, SEARCH_CHUNK_BYTES / 2);
    let mut remaining: Vec<String> = tokens;
    let mut chunk = vec![0u8; SEARCH_CHUNK_BYTES];
    let mut pending: Vec<u8> = Vec::with_capacity(SEARCH_CHUNK_BYTES + overlap);
    let mut lower_buf: Vec<u8> = Vec::with_capacity(SEARCH_CHUNK_BYTES + overlap);
    let mut decoded_buf: Vec<u8> = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            outcome.cancelled = true;
            return outcome;
        }
        match file.read(&mut chunk) {
            Ok(0) => {
                outcome.complete = true;
                outcome.matched = remaining.is_empty();
                return outcome;
            }
            Ok(read) => {
                outcome.scanned_bytes += read as u64;
                pending.extend_from_slice(&chunk[..read]);
                lower_buf.clear();
                lower_buf.extend(pending.iter().map(u8::to_ascii_lowercase));
                remaining.retain(|token| !bytes_contain(&lower_buf, token.as_bytes()));
                if remaining.is_empty() {
                    outcome.matched = true;
                    outcome.complete = true;
                    return outcome;
                }
                if pending.contains(&b'\\')
                    && (bytes_contain(&pending, b"\\u")
                        || remaining
                            .iter()
                            .any(|token| token_can_be_json_escaped(token.as_bytes())))
                {
                    unescape_json_into_lower(&pending, &mut decoded_buf);
                    remaining.retain(|token| !bytes_contain(&decoded_buf, token.as_bytes()));
                    if remaining.is_empty() {
                        outcome.matched = true;
                        outcome.complete = true;
                        return outcome;
                    }
                }
                // Keep only the suffix that can participate in a match (raw or
                // JSON-escaped) straddling the next chunk boundary.
                if pending.len() > overlap {
                    let discard = pending.len() - overlap;
                    pending.drain(..discard);
                }
            }
            Err(_) => {
                outcome.read_error = true;
                return outcome;
            }
        }
    }
}

/// Legacy boolean wrapper around [`search_session_content`].
///
/// The third argument is ignored: a fixed byte cap is exactly the defect this
/// API replaces. Callers that need cancellation should use
/// [`search_session_content`] directly.
pub fn session_contains(path: &Path, needle: &str, _max_bytes: u64) -> bool {
    search_session_content(path, needle, &AtomicBool::new(false)).matched
}

/// Visit complete JSONL records from the end of `path` towards its start.
///
/// At most [`MAX_EXCERPT_SCAN_BYTES`] of the file is read. The scan uses a
/// fixed chunk and one ring buffer, so memory stays bounded even for a
/// multi-hundred-MiB journal. A record split across chunks is reassembled; if
/// the budget ends inside a record, that partial record is not visited.
fn for_each_line_reverse<F>(
    path: &Path,
    lineage: Option<&mut Option<SessionLineageRecord>>,
    mut visit: F,
) where
    F: FnMut(&[u8]) -> bool,
{
    let Ok(mut file) = File::open(path) else {
        return;
    };
    let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
        return;
    };
    let mut pos = len;
    let mut scanned = 0u64;
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut chunk = vec![0u8; EXCERPT_CHUNK_BYTES];
    let mut record = Vec::new();
    // A paired ledger supplies the turn count and preview, but the lineage
    // header lives in the transcript. Reuse the excerpt read for small files.
    let mut header = lineage.filter(|slot| slot.is_none());
    if len > EXCERPT_CHUNK_BYTES as u64 {
        if let Some(slot) = header.take() {
            if file.read_exact(&mut chunk).is_ok() {
                *slot = lineage_header(&chunk);
            }
        }
    }
    loop {
        if pos == 0 {
            if !tail.is_empty() {
                visit(tail.make_contiguous());
            }
            return;
        }
        if scanned >= MAX_EXCERPT_SCAN_BYTES {
            return;
        }
        let take = pos
            .min(EXCERPT_CHUNK_BYTES as u64)
            .min(MAX_EXCERPT_SCAN_BYTES - scanned) as usize;
        if take == 0 {
            return;
        }
        pos -= take as u64;
        scanned += take as u64;
        if file.seek(SeekFrom::Start(pos)).is_err() || file.read_exact(&mut chunk[..take]).is_err()
        {
            return;
        }
        if let Some(slot) = header.take() {
            *slot = lineage_header(&chunk[..take]);
        }
        let mut end = take;
        while let Some(newline) = chunk[..end].iter().rposition(|byte| *byte == b'\n') {
            // `start` is the earliest known part of this record; `tail` holds
            // its later bytes from chunks already read.
            let start = &chunk[newline + 1..end];
            if tail.is_empty() {
                if !start.is_empty() && !visit(start) {
                    return;
                }
            } else {
                record.clear();
                record.reserve(start.len() + tail.len());
                record.extend_from_slice(start);
                record.extend(tail.iter().copied());
                if !record.is_empty() && !visit(&record) {
                    return;
                }
                tail.clear();
            }
            end = newline;
        }
        if end > 0 {
            // Earlier bytes belong at the front of the ring buffer.
            for byte in chunk[..end].iter().rev() {
                tail.push_front(*byte);
            }
            while tail.len() > MAX_EXCERPT_SCAN_BYTES as usize {
                tail.pop_front();
            }
        }
        if pos == 0 {
            if !tail.is_empty() {
                visit(tail.make_contiguous());
            }
            return;
        }
    }
}

#[cfg(test)]
fn scan_session_tail(path: &Path, source: &SessionSource) -> Option<String> {
    let detail = scan_tail_detail(path, source, None);
    (!detail.excerpt.is_empty()).then_some(detail.excerpt)
}

#[derive(Default)]
struct TailScan {
    excerpt: String,
    latest_user: Option<String>,
}

/// Read complete records backwards from the end of a session file and return
/// both the bounded excerpt (newest turn last, collapsed to one line) and the
/// raw text of the most recent user turn.
fn scan_tail_detail(
    path: &Path,
    source: &SessionSource,
    lineage: Option<&mut Option<SessionLineageRecord>>,
) -> TailScan {
    let mut selected: VecDeque<String> = VecDeque::new();
    let mut latest_user: Option<String> = None;
    let mut used = 0usize;
    let mut found = false;
    for_each_line_reverse(path, lineage, |line| {
        if !line_might_have_user_text(line, source) {
            return true;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return true;
        };
        let Some(raw_text) = user_text(&value, source) else {
            return true;
        };
        let trimmed = raw_text.trim();
        if trimmed.is_empty() {
            return true;
        }
        if latest_user.is_none() {
            latest_user = Some(trimmed.to_string());
        }
        let text = collapse_whitespace(trimmed);
        if text.is_empty() {
            return true;
        }
        found = true;
        let length = text.chars().count();
        let separator = usize::from(!selected.is_empty());
        if used + length + separator <= MAX_EXCERPT_CHARS {
            selected.push_front(text);
            used += length + separator;
            true
        } else {
            let remaining = MAX_EXCERPT_CHARS.saturating_sub(used + separator);
            if remaining > 0 {
                let piece = if selected.is_empty() {
                    // This is the newest message and it is larger than the
                    // whole excerpt: keep its ending, which is the latest
                    // content the user needs to recognize.
                    tail_chars(&text, remaining)
                } else {
                    truncate_chars(&text, remaining)
                };
                selected.push_front(piece);
            }
            false
        }
    });
    TailScan {
        excerpt: if found {
            selected.into_iter().collect::<Vec<_>>().join(" ")
        } else {
            String::new()
        },
        latest_user,
    }
}

/// Pull verbatim user text out of each harness's JSONL dialect.
fn user_text(value: &Value, source: &SessionSource) -> Option<String> {
    match source {
        SessionSource::MorpheusTab => (value["role"] == "user")
            .then(|| value["text"].as_str().map(str::to_owned))
            .flatten(),
        SessionSource::Pi | SessionSource::Omp => {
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
        SessionSource::Qwen => {
            if value.get("type").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let message = value.get("message")?;
            if message.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            parts_text(message)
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
                    Some("tool_result") | Some("tool_use") | Some("toolCall")
                    | Some("thinking") | Some("image") | Some("input_image") => {}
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

/// qwen-code stores message content as `message.parts[]`: visible text is
/// `{"text": ...}`, while tool traffic uses `functionCall`/`functionResponse`.
/// Keep only the text parts so titles, intent, and replay ignore tool payloads.
fn parts_text(message: &Value) -> Option<String> {
    let parts = message.get("parts").and_then(Value::as_array)?;
    let mut text_parts = Vec::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if !text.trim().is_empty() {
                text_parts.push(text);
            }
        }
    }
    if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join("\n"))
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

/// Resolve the best on-disk transcript file for a session. For Antigravity,
/// prefer sibling `transcript_full.jsonl` when present so compacted entries
/// (`[truncated]`) in `transcript.jsonl` are never served to replay or handoff.
fn resolve_session_read_path<'a>(
    path: &'a Path,
    source: &SessionSource,
) -> std::borrow::Cow<'a, Path> {
    if *source == SessionSource::Agy
        && path.file_name().and_then(|n| n.to_str()) == Some("transcript.jsonl")
    {
        let sibling = path.with_file_name("transcript_full.jsonl");
        if sibling.is_file() {
            return std::borrow::Cow::Owned(sibling);
        }
    }
    std::borrow::Cow::Borrowed(path)
}

/// Read a JSONL session and return up to the last six user messages verbatim,
/// clamped to a sane character budget.
pub fn extract_verbatim_intent(path: &Path, source: SessionSource) -> Result<String> {
    if source == SessionSource::MorpheusTab {
        return extract_morpheus_intent(path);
    }

    let read_path = resolve_session_read_path(path, &source);
    let text = read_bounded_session_text(&read_path)?;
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

    // If the file exceeded `MAX_FULL_INTENT_READ_BYTES` and the tail window
    // contained only large assistant/tool payloads, stream the full file so we
    // never drop user intent that exists on disk.
    if recent.is_empty() {
        if let Ok(replay) = extract_conversation_replay(path, source) {
            for message in replay.messages {
                if message.role != PreviewRole::User {
                    continue;
                }
                let text = message.text.trim();
                if text.is_empty() {
                    continue;
                }
                if recent.len() == MAX_USER_MESSAGES {
                    recent.pop_front();
                }
                recent.push_back(text.to_string());
            }
        }
    }

    let joined = recent.into_iter().collect::<Vec<_>>().join("\n\n");
    Ok(clamp_intent(joined))
}

/// Extract the full, untruncated conversation replay from a Morpheus or foreign
/// `.jsonl` session (user prompts, assistant replies, tool calls + error/duration
/// status, and model/token metadata) so Morpheus can render the session natively
/// without re-sending the history to the model.
///
/// Streams line-by-line with raw pre-filtering before JSON decoding so even
/// multi-megabyte transcripts open rapidly with bounded memory.
pub fn extract_conversation_replay(
    path: &Path,
    source: SessionSource,
) -> Result<ConversationReplay> {
    if source == SessionSource::MorpheusTab {
        let transcript_path = transcript_for_log(path);
        let Some(transcript_path) = transcript_path.filter(|p| p.is_file()) else {
            return Ok(ConversationReplay {
                messages: Vec::new(),
                total_messages: 0,
                total_tools: 0,
                source_bytes: 0,
                truncated: false,
            });
        };
        return extract_morpheus_transcript_replay(&transcript_path);
    }

    // For Antigravity, prefer sibling `transcript_full.jsonl` when present so
    // long responses that were compacted in `transcript.jsonl` replay in full.
    let read_path = resolve_session_read_path(path, &source);

    let file = File::open(&*read_path)?;
    let source_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf: Vec<u8> = Vec::with_capacity(8 * 1024);
    let mut acc = ReplayAccumulator::new(source.prefix().to_string());

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let line_str = match std::str::from_utf8(&buf) {
            Ok(s) => s.trim(),
            Err(_) => continue,
        };
        if line_str.is_empty() || !replay_line_maybe_relevant(line_str, &source) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line_str) else {
            continue;
        };
        acc.ingest_row(&value, &source);
    }

    Ok(acc.finish(source_bytes))
}

/// Fast raw-line pre-filter before calling `serde_json::from_str` so huge
/// non-conversation rows (API request blobs, token counters, giant stdout dumps,
/// file-history snapshots) are skipped in nanoseconds.
fn replay_line_maybe_relevant(line: &str, source: &SessionSource) -> bool {
    const MAX_TOOL_OUTPUT_PARSE_BYTES: usize = 512 * 1024;
    match source {
        SessionSource::MorpheusTab => true,
        SessionSource::Agy => {
            line.contains("\"USER_INPUT\"") || line.contains("\"PLANNER_RESPONSE\"")
        }
        SessionSource::Claude => {
            let is_turn_row = line.contains("\"type\":\"user\"")
                || line.contains("\"type\": \"user\"")
                || line.contains("\"type\":\"assistant\"")
                || line.contains("\"type\": \"assistant\"");
            if !is_turn_row {
                return false;
            }
            if line.len() > MAX_TOOL_OUTPUT_PARSE_BYTES
                && line.contains("\"tool_result\"")
                && !line.contains("\"type\":\"text\"")
                && !line.contains("\"type\": \"text\"")
            {
                return false;
            }
            true
        }
        SessionSource::Codex => {
            if !(line.contains("\"response_item\"") || line.contains("\"turn_context\"")) {
                return false;
            }
            if (line.contains("\"type\":\"reasoning\"") || line.contains("\"type\": \"reasoning\""))
                && !line.contains("\"type\":\"message\"")
                && !line.contains("\"type\": \"message\"")
            {
                return false;
            }
            if line.len() > MAX_TOOL_OUTPUT_PARSE_BYTES
                && (line.contains("function_call_output")
                    || line.contains("custom_tool_call_output"))
            {
                return false;
            }
            true
        }
        SessionSource::Pi | SessionSource::Omp => {
            if !(line.contains("\"message\"") || line.contains("\"model_change\"")) {
                return false;
            }
            if line.len() > MAX_TOOL_OUTPUT_PARSE_BYTES && line.contains("\"toolResult\"") {
                return false;
            }
            true
        }
        SessionSource::Reasonix => {
            if line.len() > MAX_TOOL_OUTPUT_PARSE_BYTES
                && (line.contains("\"role\":\"tool\"") || line.contains("\"role\": \"tool\""))
                && !line.contains("\"replace\"")
            {
                return false;
            }
            line.contains("\"user\"")
                || line.contains("\"assistant\"")
                || line.contains("\"tool\"")
                || line.contains("\"replace\"")
                || line.contains("\"append\"")
        }
        SessionSource::Qwen => {
            let is_turn_row = line.contains("\"type\":\"user\"")
                || line.contains("\"type\": \"user\"")
                || line.contains("\"type\":\"assistant\"")
                || line.contains("\"type\": \"assistant\"")
                || line.contains("\"type\":\"tool_result\"")
                || line.contains("\"type\": \"tool_result\"");
            if !is_turn_row {
                return false;
            }
            // Tool results can carry whole file bodies; replay only needs the
            // status, so skip huge rows that have no visible text.
            if line.len() > MAX_TOOL_OUTPUT_PARSE_BYTES
                && line.contains("\"tool_result\"")
                && !line.contains("\"text\"")
            {
                return false;
            }
            true
        }
    }
}

#[derive(Default)]
struct TurnMeta {
    input_tokens: u64,
    output_tokens: u64,
    duration_ms: u64,
}

struct ReplayAccumulator {
    default_label: String,
    turns: Vec<PreviewMessage>,
    metas: Vec<TurnMeta>,
    /// Maps external `tool_call_id` -> `(turn_idx, tool_idx)` so tool result
    /// rows can backfill `is_error` and `duration_ms`.
    tool_index: HashMap<String, (usize, usize)>,
    current_model: Option<String>,
}

impl ReplayAccumulator {
    fn new(default_label: String) -> Self {
        Self {
            default_label,
            turns: Vec::new(),
            metas: Vec::new(),
            tool_index: HashMap::new(),
            current_model: None,
        }
    }

    fn ingest_row(&mut self, value: &Value, source: &SessionSource) {
        match source {
            SessionSource::MorpheusTab => {}
            SessionSource::Agy => self.ingest_agy(value),
            SessionSource::Claude => self.ingest_claude(value),
            SessionSource::Codex => self.ingest_codex(value),
            SessionSource::Pi | SessionSource::Omp => self.ingest_pi(value),
            SessionSource::Reasonix => self.ingest_reasonix(value),
            SessionSource::Qwen => self.ingest_qwen(value),
        }
    }

    fn push_user(&mut self, text: String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(last) = self.turns.last_mut() {
            if last.role == PreviewRole::User {
                last.text.push_str("\n\n");
                last.text.push_str(trimmed);
                return;
            }
        }
        self.turns.push(PreviewMessage {
            role: PreviewRole::User,
            label: None,
            acp_session_id: None,
            text: trimmed.to_string(),
            tools: Vec::new(),
            model: None,
            footer: None,
            thought: None,
        });
        self.metas.push(TurnMeta::default());
    }

    #[allow(clippy::too_many_arguments)]
    fn push_assistant_step(
        &mut self,
        text: Option<String>,
        tools: Vec<(Option<String>, ReplayToolCall)>,
        model: Option<String>,
        input_tokens: u64,
        output_tokens: u64,
        duration_ms: u64,
    ) {
        let cleaned_text = text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if cleaned_text.is_none() && tools.is_empty() {
            return;
        }
        if let Some(m) = &model {
            if !m.trim().is_empty() {
                self.current_model = Some(m.trim().to_string());
            }
        }
        let resolved_model = model
            .filter(|m| !m.trim().is_empty())
            .or_else(|| self.current_model.clone());

        let coalescing = self
            .turns
            .last()
            .is_some_and(|last| last.role == PreviewRole::Assistant);

        let turn_idx = if coalescing {
            self.turns.len() - 1
        } else {
            self.turns.push(PreviewMessage {
                role: PreviewRole::Assistant,
                label: Some(self.default_label.clone()),
                acp_session_id: None,
                text: String::new(),
                tools: Vec::new(),
                model: resolved_model.clone(),
                footer: None,
                thought: None,
            });
            self.metas.push(TurnMeta::default());
            self.turns.len() - 1
        };

        let turn = &mut self.turns[turn_idx];
        let meta = &mut self.metas[turn_idx];
        if let Some(body) = cleaned_text {
            if !turn.text.is_empty() {
                turn.text.push_str("\n\n");
            }
            turn.text.push_str(&body);
        }
        if resolved_model.is_some() {
            turn.model = resolved_model;
        }
        for (call_id, call) in tools {
            let tool_idx = turn.tools.len();
            turn.tools.push(call);
            if let Some(id) = call_id {
                self.tool_index.insert(id, (turn_idx, tool_idx));
            }
        }
        if input_tokens > 0 {
            meta.input_tokens = input_tokens;
        }
        meta.output_tokens = meta.output_tokens.saturating_add(output_tokens);
        meta.duration_ms = meta.duration_ms.saturating_add(duration_ms);
    }

    fn mark_tool_result(&mut self, call_id: &str, is_error: bool, duration_ms: Option<u64>) {
        if let Some(&(turn_idx, tool_idx)) = self.tool_index.get(call_id) {
            if let Some(tool) = self
                .turns
                .get_mut(turn_idx)
                .and_then(|t| t.tools.get_mut(tool_idx))
            {
                if is_error {
                    tool.is_error = true;
                }
                if duration_ms.is_some() {
                    tool.duration_ms = duration_ms;
                }
            }
        }
    }

    fn ingest_agy(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                if let Some(raw) = value.get("content").and_then(Value::as_str) {
                    self.push_user(strip_user_request_wrappers(raw));
                }
            }
            Some("PLANNER_RESPONSE") => {
                let text = value
                    .get("content")
                    .or_else(|| value.get("response"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let mut tools = Vec::new();
                if let Some(arr) = value.get("tool_calls").and_then(Value::as_array) {
                    for tc in arr {
                        let Some(name) = tc.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let summary = tc
                            .get("args")
                            .or_else(|| tc.get("arguments"))
                            .map(|a| summarize_tool_args(name, a))
                            .unwrap_or_default();
                        let id = tc.get("id").and_then(Value::as_str).map(str::to_string);
                        tools.push((
                            id,
                            ReplayToolCall {
                                tool: name.to_string(),
                                summary,
                                is_error: false,
                                duration_ms: None,
                            },
                        ));
                    }
                }
                let model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let in_tok = value
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .saturating_add(
                        value
                            .get("cache_read_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    );
                let out_tok = value
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.push_assistant_step(text, tools, model, in_tok, out_tok, 0);
            }
            _ => {}
        }
    }

    fn ingest_claude(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("user") => {
                let Some(message) = value.get("message") else {
                    return;
                };
                if message.get("role").and_then(Value::as_str) != Some("user") {
                    return;
                }
                let Some(content) = message.get("content") else {
                    return;
                };
                // First match any tool_result blocks to prior tool_use pills.
                if let Some(items) = content.as_array() {
                    for item in items {
                        if item.get("type").and_then(Value::as_str) == Some("tool_result") {
                            if let Some(id) = item.get("tool_use_id").and_then(Value::as_str) {
                                let is_err = item
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                self.mark_tool_result(id, is_err, None);
                            }
                        }
                    }
                }
                if let Some(text) = content_text(content) {
                    self.push_user(text);
                }
            }
            Some("assistant") => {
                let Some(message) = value.get("message") else {
                    return;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    return;
                }
                let Some(content) = message.get("content") else {
                    return;
                };
                let text = content_text(content);
                let mut tools = Vec::new();
                if let Some(items) = content.as_array() {
                    for item in items {
                        if item.get("type").and_then(Value::as_str) == Some("tool_use") {
                            let Some(name) = item.get("name").and_then(Value::as_str) else {
                                continue;
                            };
                            let id = item.get("id").and_then(Value::as_str).map(str::to_string);
                            let summary = item
                                .get("input")
                                .map(|a| summarize_tool_args(name, a))
                                .unwrap_or_default();
                            tools.push((
                                id,
                                ReplayToolCall {
                                    tool: name.to_string(),
                                    summary,
                                    is_error: false,
                                    duration_ms: None,
                                },
                            ));
                        }
                    }
                }
                let model = message
                    .get("model")
                    .or_else(|| value.get("requestedModel"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let usage = message.get("usage");
                let in_tok = usage
                    .and_then(|u| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .saturating_add(
                        usage
                            .and_then(|u| u.get("cache_read_input_tokens"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    );
                let out_tok = usage
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.push_assistant_step(text, tools, model, in_tok, out_tok, 0);
            }
            _ => {}
        }
    }

    fn ingest_qwen(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("user") => {
                let Some(message) = value.get("message") else {
                    return;
                };
                if message.get("role").and_then(Value::as_str) != Some("user") {
                    return;
                }
                if let Some(text) = parts_text(message) {
                    self.push_user(text);
                }
            }
            Some("assistant") => {
                let Some(message) = value.get("message") else {
                    return;
                };
                let text = parts_text(message);
                let mut tools = Vec::new();
                if let Some(parts) = message.get("parts").and_then(Value::as_array) {
                    for part in parts {
                        let Some(call) = part.get("functionCall") else {
                            continue;
                        };
                        let Some(name) = call.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let id = call.get("id").and_then(Value::as_str).map(str::to_string);
                        let summary = call
                            .get("args")
                            .map(|args| summarize_tool_args(name, args))
                            .unwrap_or_default();
                        tools.push((
                            id,
                            ReplayToolCall {
                                tool: name.to_string(),
                                summary,
                                is_error: false,
                                duration_ms: None,
                            },
                        ));
                    }
                }
                let model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let usage = value.get("usage");
                let in_tok = usage
                    .and_then(|u| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let out_tok = usage
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.push_assistant_step(text, tools, model, in_tok, out_tok, 0);
            }
            Some("tool_result") => {
                let Some(parts) = value
                    .get("message")
                    .and_then(|message| message.get("parts"))
                    .and_then(Value::as_array)
                else {
                    return;
                };
                for part in parts {
                    let Some(response) = part.get("functionResponse") else {
                        continue;
                    };
                    let Some(id) = response.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let status_error = value
                        .get("toolCallResult")
                        .and_then(|result| result.get("status"))
                        .and_then(Value::as_str)
                        == Some("error");
                    let response_error = response.pointer("/response/error").is_some();
                    self.mark_tool_result(id, status_error || response_error, None);
                }
            }
            _ => {}
        }
    }

    fn ingest_codex(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("turn_context") => {
                if let Some(model) = value
                    .get("payload")
                    .and_then(|p| p.get("model"))
                    .and_then(Value::as_str)
                {
                    if !model.trim().is_empty() {
                        self.current_model = Some(model.trim().to_string());
                    }
                }
            }
            Some("response_item") => {
                let Some(payload) = value.get("payload") else {
                    return;
                };
                match payload.get("type").and_then(Value::as_str) {
                    Some("message") => match payload.get("role").and_then(Value::as_str) {
                        Some("user") => {
                            if let Some(text) = payload.get("content").and_then(content_text) {
                                if !is_environment_context(&text) {
                                    self.push_user(text);
                                }
                            }
                        }
                        Some("assistant") => {
                            let text = payload.get("content").and_then(content_text);
                            self.push_assistant_step(text, Vec::new(), None, 0, 0, 0);
                        }
                        _ => {}
                    },
                    Some("function_call") => {
                        if let Some(name) = payload.get("name").and_then(Value::as_str) {
                            let id = payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let summary = payload
                                .get("arguments")
                                .map(|a| summarize_tool_args(name, a))
                                .unwrap_or_default();
                            self.push_assistant_step(
                                None,
                                vec![(
                                    id,
                                    ReplayToolCall {
                                        tool: name.to_string(),
                                        summary,
                                        is_error: false,
                                        duration_ms: None,
                                    },
                                )],
                                None,
                                0,
                                0,
                                0,
                            );
                        }
                    }
                    Some("custom_tool_call") => {
                        if let Some(name) = payload.get("name").and_then(Value::as_str) {
                            let id = payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let summary = payload
                                .get("input")
                                .map(|a| summarize_tool_args(name, a))
                                .unwrap_or_default();
                            self.push_assistant_step(
                                None,
                                vec![(
                                    id,
                                    ReplayToolCall {
                                        tool: name.to_string(),
                                        summary,
                                        is_error: false,
                                        duration_ms: None,
                                    },
                                )],
                                None,
                                0,
                                0,
                                0,
                            );
                        }
                    }
                    Some("function_call_output") | Some("custom_tool_call_output") => {
                        if let Some(id) = payload.get("call_id").and_then(Value::as_str) {
                            let is_err = payload
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                                || payload.get("status").and_then(Value::as_str) == Some("error");
                            self.mark_tool_result(id, is_err, None);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn ingest_pi(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("model_change") => {
                if let Some(model) = value.get("modelId").and_then(Value::as_str) {
                    if !model.trim().is_empty() {
                        self.current_model = Some(model.trim().to_string());
                    }
                }
            }
            Some("message") => {
                let Some(message) = value.get("message") else {
                    return;
                };
                match message.get("role").and_then(Value::as_str) {
                    Some("user") => {
                        if let Some(text) = message.get("content").and_then(content_text) {
                            self.push_user(text);
                        }
                    }
                    Some("assistant") => {
                        let Some(content) = message.get("content") else {
                            return;
                        };
                        let text = content_text(content);
                        let mut tools = Vec::new();
                        if let Some(items) = content.as_array() {
                            for item in items {
                                if item.get("type").and_then(Value::as_str) == Some("toolCall") {
                                    let Some(name) = item.get("name").and_then(Value::as_str)
                                    else {
                                        continue;
                                    };
                                    let id =
                                        item.get("id").and_then(Value::as_str).map(str::to_string);
                                    let summary = item
                                        .get("arguments")
                                        .map(|a| summarize_tool_args(name, a))
                                        .unwrap_or_default();
                                    tools.push((
                                        id,
                                        ReplayToolCall {
                                            tool: name.to_string(),
                                            summary,
                                            is_error: false,
                                            duration_ms: None,
                                        },
                                    ));
                                }
                            }
                        }
                        let model = message
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let usage = message.get("usage");
                        let in_tok = usage
                            .and_then(|u| u.get("input"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .saturating_add(
                                usage
                                    .and_then(|u| u.get("cacheRead"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                            );
                        let out_tok = usage
                            .and_then(|u| u.get("output"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        self.push_assistant_step(text, tools, model, in_tok, out_tok, 0);
                    }
                    Some("toolResult") => {
                        if let Some(id) = message.get("toolCallId").and_then(Value::as_str) {
                            let is_err = message
                                .get("isError")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            self.mark_tool_result(id, is_err, None);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn ingest_reasonix(&mut self, value: &Value) {
        // Support Reasonix event-sourced `.events.jsonl` snapshots (`replace`/`append`).
        match value.get("type").and_then(Value::as_str) {
            Some("replace") => {
                if let Some(msgs) = value.get("messages").and_then(Value::as_array) {
                    self.turns.clear();
                    self.metas.clear();
                    self.tool_index.clear();
                    for msg in msgs {
                        self.ingest_reasonix_message(msg);
                    }
                }
                return;
            }
            Some("append") => {
                if let Some(msgs) = value.get("messages").and_then(Value::as_array) {
                    for msg in msgs {
                        self.ingest_reasonix_message(msg);
                    }
                }
                return;
            }
            _ => {}
        }
        let target = value.get("message").unwrap_or(value);
        self.ingest_reasonix_message(target);
    }

    fn ingest_reasonix_message(&mut self, msg: &Value) {
        match msg.get("role").and_then(Value::as_str) {
            Some("user") => {
                if let Some(text) = msg.get("content").and_then(content_text) {
                    self.push_user(text);
                }
            }
            Some("assistant") => {
                let text = msg.get("content").and_then(content_text);
                let mut tools = Vec::new();
                if let Some(arr) = msg.get("tool_calls").and_then(Value::as_array) {
                    for tc in arr {
                        let name = tc
                            .get("resolved_name")
                            .or_else(|| tc.get("name"))
                            .or_else(|| tc.get("function").and_then(|f| f.get("name")))
                            .and_then(Value::as_str);
                        let Some(name) = name else {
                            continue;
                        };
                        let id = tc.get("id").and_then(Value::as_str).map(str::to_string);
                        let args = tc
                            .get("arguments")
                            .or_else(|| tc.get("function").and_then(|f| f.get("arguments")));
                        let summary = args
                            .map(|a| summarize_tool_args(name, a))
                            .unwrap_or_default();
                        tools.push((
                            id,
                            ReplayToolCall {
                                tool: name.to_string(),
                                summary,
                                is_error: false,
                                duration_ms: None,
                            },
                        ));
                    }
                }
                let model = msg
                    .get("modelRef")
                    .or_else(|| msg.get("model"))
                    .and_then(Value::as_str)
                    .map(|m| m.rsplit('/').next().unwrap_or(m).to_string());
                let dur = msg
                    .get("workDurationMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.push_assistant_step(text, tools, model, 0, 0, dur);
            }
            Some("tool") => {
                if let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) {
                    let exec = msg.get("tool_execution");
                    let exit_code = exec.and_then(|e| e.get("exitCode")).and_then(Value::as_i64);
                    let state_err =
                        exec.and_then(|e| e.get("state")).and_then(Value::as_str) == Some("failed");
                    let is_err = exit_code.is_some_and(|c| c != 0) || state_err;
                    let dur = exec
                        .and_then(|e| e.get("durationMs"))
                        .and_then(Value::as_u64);
                    self.mark_tool_result(id, is_err, dur);
                }
            }
            _ => {}
        }
    }

    fn finish(mut self, source_bytes: u64) -> ConversationReplay {
        let mut total_tools = 0usize;
        for (turn, meta) in self.turns.iter_mut().zip(self.metas.iter()) {
            total_tools = total_tools.saturating_add(turn.tools.len());
            if turn.role == PreviewRole::Assistant && turn.footer.is_none() {
                turn.footer = Some(format_replay_footer(
                    turn.model.as_deref(),
                    turn.tools.len(),
                    meta,
                ));
            }
        }
        let total_messages = self.turns.len();
        ConversationReplay {
            messages: self.turns,
            total_messages,
            total_tools,
            source_bytes,
            truncated: false,
        }
    }
}

fn format_replay_footer(model: Option<&str>, tool_count: usize, meta: &TurnMeta) -> String {
    let mut parts = Vec::new();
    if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
        parts.push(m.trim().to_string());
    }
    if tool_count > 0 {
        parts.push(format!(
            "{tool_count} {}",
            if tool_count == 1 { "tool" } else { "tools" }
        ));
    }
    if meta.duration_ms > 0 {
        if meta.duration_ms < 1000 {
            parts.push(format!("{}ms", meta.duration_ms));
        } else {
            parts.push(format!("{:.1}s", meta.duration_ms as f64 / 1000.0));
        }
    }
    if meta.input_tokens > 0 || meta.output_tokens > 0 {
        parts.push(format!(
            "{} in · {} out",
            format_compact_count(meta.input_tokens),
            format_compact_count(meta.output_tokens),
        ));
    }
    if parts.is_empty() {
        "replayed".to_string()
    } else {
        parts.join(" · ")
    }
}

fn format_compact_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Produce a crisp single-line argument summary for a replayed tool pill.
fn summarize_tool_args(_tool_name: &str, raw: &Value) -> String {
    const MAX_LEN: usize = 96;
    let parsed_owned: Option<Value>;
    let obj_val = match raw {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                parsed_owned = serde_json::from_str::<Value>(trimmed).ok();
                parsed_owned.as_ref().unwrap_or(raw)
            } else {
                return truncate_chars(&collapse_whitespace(trimmed), MAX_LEN);
            }
        }
        other => other,
    };

    if let Some(map) = obj_val.as_object() {
        // Priority keys covering Bash/Read/Write/Edit/Grep/Glob/Web/Agy tools.
        const PRIORITY_KEYS: &[&str] = &[
            "description",
            "toolSummary",
            "command",
            "CommandLine",
            "cmd",
            "file_path",
            "path",
            "Path",
            "TargetFile",
            "AbsolutePath",
            "pattern",
            "Query",
            "query",
            "SearchPath",
            "DirectoryPath",
            "url",
            "Url",
            "Prompt",
        ];
        for key in PRIORITY_KEYS {
            if let Some(val) = map.get(*key).and_then(Value::as_str) {
                let clean = collapse_whitespace(val);
                if !clean.is_empty() {
                    return truncate_chars(&clean, MAX_LEN);
                }
            }
        }
        for (_, v) in map {
            if let Some(s) = v.as_str() {
                let clean = collapse_whitespace(s);
                if !clean.is_empty() {
                    return truncate_chars(&clean, MAX_LEN);
                }
            }
        }
    }
    String::new()
}

fn extract_morpheus_transcript_replay(path: &Path) -> Result<ConversationReplay> {
    let file = File::open(path)?;
    file.lock_shared()?;
    let source_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw = Vec::with_capacity(4096);
    let mut turns: Vec<PreviewMessage> = Vec::new();
    let mut total_tools = 0usize;
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if bytes_contain(trimmed.as_bytes(), b"\"session_lineage\"")
            || bytes_contain(trimmed.as_bytes(), b"\"session_meta\"")
        {
            if let Ok(row) = serde_json::from_str::<Value>(trimmed) {
                if matches!(
                    row.get("kind").and_then(Value::as_str),
                    Some("session_lineage" | "session_meta")
                ) {
                    continue;
                }
            }
        }
        let Ok(msg) = serde_json::from_str::<PreviewMessage>(trimmed) else {
            continue;
        };
        if msg.text.trim().is_empty() && msg.tools.is_empty() {
            continue;
        }
        total_tools = total_tools.saturating_add(msg.tools.len());
        turns.push(msg);
    }
    let total_messages = turns.len();
    Ok(ConversationReplay {
        messages: turns,
        total_messages,
        total_tools,
        source_bytes,
        truncated: false,
    })
}

/// Extract a bounded, display-only tail preview of a conversation (both user
/// and assistant messages) so `/resume` can orient the user visually without
/// sending the full history back to the model.
pub fn extract_conversation_preview(
    path: &Path,
    source: SessionSource,
    max_messages: usize,
    max_chars_per_message: usize,
) -> Result<ConversationPreview> {
    if max_messages == 0 {
        return Ok(ConversationPreview {
            messages: Vec::new(),
            total_messages: 0,
            truncated: false,
        });
    }
    let replay = extract_conversation_replay(path, source)?;
    Ok(finalize_preview(
        replay.messages,
        max_messages,
        max_chars_per_message,
    ))
}

fn finalize_preview(
    turns: Vec<PreviewMessage>,
    max_messages: usize,
    max_chars_per_message: usize,
) -> ConversationPreview {
    let total_messages = turns.len();
    let truncated = total_messages > max_messages;
    let start = total_messages.saturating_sub(max_messages);
    let messages = turns
        .into_iter()
        .skip(start)
        .map(|mut msg| {
            msg.text = clamp_preview_message(&msg.text, max_chars_per_message);
            msg
        })
        .collect();
    ConversationPreview {
        messages,
        total_messages,
        truncated,
    }
}

/// Clamp a single preview message while keeping both its opening context and
/// its final conclusion (which is usually the answer on multi-step turns).
fn clamp_preview_message(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let marker = "\n…\n";
    let marker_len = marker.chars().count();
    if max_chars <= marker_len + 4 {
        return truncate_chars(text, max_chars);
    }
    let budget = max_chars - marker_len;
    let head_len = budget / 3;
    let tail_len = budget - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(char_count - tail_len).collect();
    format!("{}{marker}{}", head.trim_end(), tail.trim_start())
}

/// A resumed Morpheus tab carries the user's actual turns from its visual
/// transcript. The ledger is only a compact action log and often has no prompt
/// text at all, so reading it first produced empty handoffs for short
/// conversations. Fall back to the ledger actions only when no transcript
/// exists.
fn extract_morpheus_intent(path: &Path) -> Result<String> {
    if let Some(transcript) = transcript_for_log(path).filter(|path| path.is_file()) {
        let replay = extract_morpheus_transcript_replay(&transcript)?;
        let mut recent: VecDeque<String> = VecDeque::new();
        for message in replay.messages {
            if message.role != PreviewRole::User {
                continue;
            }
            let text = message.text.trim();
            if text.is_empty() {
                continue;
            }
            if recent.len() == MAX_USER_MESSAGES {
                recent.pop_front();
            }
            recent.push_back(text.to_string());
        }
        if !recent.is_empty() {
            return Ok(clamp_intent(
                recent.into_iter().collect::<Vec<_>>().join("\n\n"),
            ));
        }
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

/// Strip leading `[MORPHEUS PLAN PROTOCOL]...---` and `[MORPHEUS HANDOFF ...]...---`
/// wrapper blocks when deriving clean metadata (`opening_prompt`, `latest_prompt`,
/// `title`). Verbatim replay is unaffected.
pub fn strip_morpheus_wrappers(text: &str) -> String {
    let mut rest = text.trim();
    loop {
        let starts_wrapper =
            rest.starts_with("[MORPHEUS PLAN PROTOCOL]") || rest.starts_with("[MORPHEUS HANDOFF");
        if !starts_wrapper {
            break;
        }
        if let Some(sep) = find_wrapper_separator(rest) {
            let after = rest[sep..].trim();
            if !after.is_empty() {
                rest = after;
                continue;
            }
        }
        break;
    }
    rest.to_string()
}

/// Find the byte offset immediately after a `---` separator line inside a
/// Morpheus wrapper block.
fn find_wrapper_separator(text: &str) -> Option<usize> {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        offset += line.len();
        if line.trim() == "---" {
            return Some(offset);
        }
    }
    None
}

fn clean_prompt_for_metadata(raw: &str) -> String {
    let stripped = strip_morpheus_wrappers(raw);
    let collapsed = collapse_whitespace(&stripped);
    truncate_chars(&collapsed, MAX_EXCERPT_CHARS)
}

fn is_short_confirmation(text: &str) -> bool {
    let trimmed = text.trim().trim_end_matches(['!', '.', ',', '?']).trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "yes"
            | "ok"
            | "okay"
            | "bet"
            | "sure"
            | "thanks"
            | "thank you"
            | "done"
            | "go"
            | "lgtm"
            | "looks good"
            | "proceed"
            | "continue"
            | "sounds good"
            | "ship it"
    ) {
        return true;
    }
    let has_code_symbol = trimmed.chars().any(|ch| {
        matches!(
            ch,
            '`' | '/'
                | '\\'
                | ':'
                | '('
                | ')'
                | '_'
                | '-'
                | '='
                | '{'
                | '}'
                | '['
                | ']'
                | '<'
                | '>'
                | '#'
                | '@'
                | '$'
                | '.'
        )
    });
    trimmed.chars().count() <= 12 && !has_code_symbol
}

fn build_clean_title(first: Option<&str>, last: Option<&str>) -> String {
    let first = first
        .map(collapse_whitespace)
        .filter(|text| !text.is_empty());
    let last = last
        .map(collapse_whitespace)
        .filter(|text| !text.is_empty());
    let title = match (first, last) {
        (Some(first), Some(last)) if first != last => {
            if is_short_confirmation(&last) && !is_short_confirmation(&first) {
                first
            } else {
                format!("{first} … {last}")
            }
        }
        (Some(first), _) => first,
        (None, Some(last)) => last,
        (None, None) => "untitled session".to_string(),
    };
    truncate_chars(&title, MAX_TITLE_CHARS)
}

fn encode_claude_project_dir(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

fn encode_claude_project_dir_slashes(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|ch| if ch == '/' || ch == '\\' { '-' } else { ch })
        .collect()
}

fn claude_project_dir_name(session_path: &Path) -> Option<&str> {
    let mut parent = session_path.parent()?;
    if parent.file_name().and_then(|n| n.to_str()) == Some("subagents") {
        parent = parent.parent()?;
    }
    let projects = parent.parent()?;
    if projects.file_name().and_then(|n| n.to_str()) != Some("projects") {
        return None;
    }
    parent.file_name()?.to_str()
}

fn qwen_project_dir_name(session_path: &Path) -> Option<&str> {
    let mut parent = session_path.parent()?;
    if parent.file_name().and_then(|n| n.to_str()) == Some("chats") {
        parent = parent.parent()?;
    }
    let projects = parent.parent()?;
    if projects.file_name().and_then(|n| n.to_str()) != Some("projects") {
        return None;
    }
    parent.file_name()?.to_str()
}

fn normalize_lexical_workspace(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "/" {
        return PathBuf::from("/");
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        PathBuf::from(trimmed)
    } else {
        PathBuf::from(stripped)
    }
}

fn find_git_root_in_process(path: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Precomputed workspace matcher for fast, zero-subprocess per-session checks
/// across thousands of sessions (e.g. TUI `/resume` rendering and `session_recall`),
/// enforcing nested independent git-repo boundaries with cached O(1) lookups.
#[derive(Debug)]
pub struct WorkspaceMatcher {
    target_raw: PathBuf,
    target_raw_str: String,
    target_canon: PathBuf,
    target_canon_str: String,
    target_git_root: Option<PathBuf>,
    target_git_root_str: Option<String>,
    default_tabs: Vec<String>,
    default_tab_prefixes: Vec<String>,
    encoded_project_dirs: Vec<String>,
    cache: std::sync::Mutex<std::collections::HashMap<String, bool>>,
}

impl Clone for WorkspaceMatcher {
    fn clone(&self) -> Self {
        Self {
            target_raw: self.target_raw.clone(),
            target_raw_str: self.target_raw_str.clone(),
            target_canon: self.target_canon.clone(),
            target_canon_str: self.target_canon_str.clone(),
            target_git_root: self.target_git_root.clone(),
            target_git_root_str: self.target_git_root_str.clone(),
            default_tabs: self.default_tabs.clone(),
            default_tab_prefixes: self.default_tab_prefixes.clone(),
            encoded_project_dirs: self.encoded_project_dirs.clone(),
            cache: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl WorkspaceMatcher {
    /// Precompute canonical workspace, canonical git root (in-process, zero
    /// git subprocesses), default Morpheus tab names/prefixes, and Claude/Qwen
    /// encoded project dir slugs once.
    pub fn new(workspace: &Path) -> Self {
        let target_raw = normalize_lexical_workspace(&workspace.to_string_lossy());
        let target_raw_str = target_raw.to_string_lossy().into_owned();
        let target_canon = canonical_workspace_path(workspace);
        let target_canon_str = target_canon.to_string_lossy().into_owned();
        let target_git_root =
            find_git_root_in_process(&target_canon).map(|p| canonical_workspace_path(&p));
        let target_git_root_str = target_git_root
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());

        let mut default_tabs = Vec::new();
        let mut push_tab = |tab: String| {
            if !default_tabs.contains(&tab) {
                default_tabs.push(tab);
            }
        };
        push_tab(default_tab_for_workspace(&target_canon));
        if let Some(ref root) = target_git_root {
            push_tab(default_tab_for_workspace(root));
        }
        let default_tab_prefixes = default_tabs.iter().map(|tab| format!("{tab}-")).collect();

        let mut encoded_project_dirs = Vec::new();
        let mut push_encoded = |p: &Path| {
            for slug in [
                encode_claude_project_dir(p),
                encode_claude_project_dir_slashes(p),
            ] {
                if !encoded_project_dirs.contains(&slug) {
                    encoded_project_dirs.push(slug);
                }
            }
        };
        push_encoded(&target_canon);
        if target_raw != target_canon {
            push_encoded(&target_raw);
        }
        if let Some(ref root) = target_git_root {
            push_encoded(root);
        }

        Self {
            target_raw,
            target_raw_str,
            target_canon,
            target_canon_str,
            target_git_root,
            target_git_root_str,
            default_tabs,
            default_tab_prefixes,
            encoded_project_dirs,
            cache: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn matches_fallback_without_workspace(&self, session: &ResumableSession) -> bool {
        match session.source {
            SessionSource::MorpheusTab => {
                let matches_tab = |id: &str| {
                    self.default_tabs.iter().any(|t| id == t)
                        || self
                            .default_tab_prefixes
                            .iter()
                            .any(|prefix| id.starts_with(prefix))
                };
                if matches_tab(&session.id) {
                    return true;
                }
                if let Some(root_id) = session
                    .lineage
                    .as_deref()
                    .and_then(|l| l.root_conversation_id.as_deref())
                {
                    if matches_tab(root_id) {
                        return true;
                    }
                }
                false
            }
            SessionSource::Claude => claude_project_dir_name(&session.path)
                .is_some_and(|dir| self.encoded_project_dirs.iter().any(|s| s == dir)),
            SessionSource::Qwen => qwen_project_dir_name(&session.path)
                .is_some_and(|dir| self.encoded_project_dirs.iter().any(|s| s == dir)),
            _ => false,
        }
    }

    /// Workspace match enforcing nested independent git-repo boundaries with
    /// zero git subprocesses and cached O(1) lookups per distinct workspace.
    ///
    /// Never matches subdirectories when the target workspace is not inside a
    /// Git repository (e.g. `$HOME` or `~/Documents`).
    pub fn matches(&self, session: &ResumableSession) -> bool {
        if let Some(ws) = session
            .workspace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if ws == self.target_canon_str
                || ws == self.target_raw_str
                || self.target_git_root_str.as_deref() == Some(ws)
            {
                return true;
            }
            if let Ok(cache) = self.cache.lock() {
                if let Some(&hit) = cache.get(ws) {
                    return hit;
                }
            }

            let ws_path = normalize_lexical_workspace(ws);
            let resolved_ws = canonical_workspace_path(&ws_path);
            let matched = if let Some(ref target_root) = self.target_git_root {
                if resolved_ws == *target_root {
                    true
                } else if !resolved_ws.starts_with(target_root) {
                    false
                } else {
                    let mut crossed_nested_repo = false;
                    for ancestor in resolved_ws.ancestors() {
                        if ancestor == target_root {
                            break;
                        }
                        if ancestor.join(".git").exists() {
                            crossed_nested_repo = true;
                            break;
                        }
                    }
                    !crossed_nested_repo
                }
            } else {
                resolved_ws == self.target_canon
            };

            if let Ok(mut cache) = self.cache.lock() {
                cache.insert(ws.to_string(), matched);
            }
            return matched;
        }
        self.matches_fallback_without_workspace(session)
    }
}

/// Return `true` when `session` belongs to `workspace`:
///
/// 1. Explicit `session.workspace` matches `workspace` (exact canonical match,
///    or same git repository root when `workspace` is inside a git repo —
///    never crossing into nested independent git repos or leaking from `$HOME`).
/// 2. Legacy `MorpheusTab` (without `session.workspace`) whose `id` matches
///    `default_tab_for_workspace(workspace)` exactly or as a `"-"` prefix.
/// 3. `Claude` or `Qwen` session (without `session.workspace`) stored under
///    `~/.claude/projects/<encoded-cwd>/` or `~/.qwen/projects/<encoded-cwd>/chats/`
///    matching `workspace` or its git root.
pub fn session_matches_workspace(session: &ResumableSession, workspace: &Path) -> bool {
    WorkspaceMatcher::new(workspace).matches(session)
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_none() {
        prefix
    } else {
        let mut out: String = prefix.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Keep the end of `text`, which is where the latest content lives.
fn tail_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out = String::with_capacity(text.len());
    out.push('…');
    out.extend(text.chars().skip(count - keep));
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
    let packet = HandoffPacket::new(
        intent,
        handles,
        latest_mark,
        session.source_label.clone(),
        target_harness,
    )
    .with_conversation(verbatim_messages(&session.path, session.source.clone()));
    let mut packet = packet;
    engine.seal_handoff_reference(&mut packet)?;
    Ok(packet)
}

/// The user/assistant turns exactly as the source transcript stores them (best
/// effort; empty when the transcript cannot be replayed). The packet decides
/// how much travels on the wire and folds the rest into its reference document.
fn verbatim_messages(path: &Path, source: SessionSource) -> Vec<HandoffMessage> {
    let Ok(replay) = extract_conversation_replay(path, source) else {
        return Vec::new();
    };
    replay
        .messages
        .into_iter()
        .filter_map(|message| {
            let text = message.text.trim();
            if text.is_empty() {
                return None;
            }
            match message.role {
                PreviewRole::User => Some(HandoffMessage::new("user", text)),
                PreviewRole::Assistant => Some(HandoffMessage::new("assistant", text)),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MorpheusEngine;

    #[test]
    fn acp_resume_ids_are_bound_to_the_last_reply_and_matching_harness() {
        let root = crate::test_support::temp_dir("acp-resume-id");
        let state = root.join("state");
        let home = root.join("home");
        let reasonix = home.join(".reasonix/sessions/abc.events.jsonl");
        std::fs::create_dir_all(reasonix.parent().unwrap()).unwrap();
        std::fs::write(reasonix, r#"{"role":"user","content":"remember"}"#).unwrap();
        let reply: PreviewMessage = serde_json::from_value(serde_json::json!({
            "role": "assistant", "label": "agy", "text": "saved", "acp_session_id": "opaque-7"
        }))
        .unwrap();
        append_morpheus_transcript_message(&state, "host", "main", reply).unwrap();
        let sessions = discover_resumable_sessions_in(&state, "host", &home);
        let rx = sessions
            .iter()
            .find(|s| s.source == SessionSource::Reasonix)
            .unwrap();
        assert_eq!(rx.full_label(), "reasonix/abc.events");
        assert_eq!(rx.acp_session_id("reasonix", None), Some("abc"));
        assert_eq!(rx.acp_session_id("agy", None), None);
        let tab = sessions
            .iter()
            .find(|s| s.source == SessionSource::MorpheusTab)
            .unwrap();
        let replay = extract_conversation_replay(&tab.path, tab.source.clone()).unwrap();
        assert_eq!(
            tab.acp_session_id("agy", replay.messages.last()),
            Some("opaque-7")
        );
        assert_eq!(tab.acp_session_id("reasonix", replay.messages.last()), None);
        // A newer, unacknowledged prompt must not be lost by reloading the
        // preceding reply's session. Old transcripts have no binding either.
        append_morpheus_transcript_turn(&state, "host", "main", PreviewRole::User, None, "later")
            .unwrap();
        let replay = extract_conversation_replay(&tab.path, tab.source.clone()).unwrap();
        assert_eq!(tab.acp_session_id("agy", replay.messages.last()), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn session_date_filters_reject_overflow_and_impossible_dates_without_losing_text() {
        for raw in [
            "after:9223372036854775807-12-31",
            "before:2100-02-29",
            "after:2026-04-31",
        ] {
            assert_eq!(ParsedSessionQuery::parse(raw).text.as_deref(), Some(raw));
        }
        let epoch = ParsedSessionQuery::parse("after:1970-01-01 before:1970-01-01");
        assert_eq!(epoch.after_unix_ms, Some(0));
        assert_eq!(epoch.before_unix_ms, Some(86_399_999));
        assert_eq!(
            parse_ymd_unix_ms("2000-02-29", false),
            Some(951_782_400_000)
        );
    }

    #[test]
    fn paired_transcript_lineage_survives_retries_and_overrides_role_in_tab_name() {
        let state = crate::test_support::temp_dir("paired-lineage");
        let child =
            SessionLineageRecord::delegated("team-reviewer", None, "implementer", None, None);
        let tab = child.agent_id.as_deref().unwrap();
        let engine = MorpheusEngine::open(&state, "host", tab).unwrap();
        child.record_child(&engine, "implementer").unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            tab,
            PreviewRole::User,
            None,
            &"long conversation ".repeat(1000),
        )
        .unwrap();
        child.record_child(&engine, "implementer").unwrap();
        let path = morpheus_transcript_path(&state, "host", tab);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
        std::fs::write(state.join(format!("logs/host-{tab}.jsonl")), "{}\n").unwrap();
        let rows = discover_resumable_sessions_in(&state, "host", &state);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].lineage.as_deref(), Some(&child));
        assert!(rows[0].is_child);
        assert!(ParsedSessionQuery::parse("role:implementer").matches_filters(&rows[0]));
        assert!(!ParsedSessionQuery::parse("role:reviewer").matches_filters(&rows[0]));
        assert_eq!(
            extract_morpheus_transcript_replay(&path)
                .unwrap()
                .total_messages,
            1
        );
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn invalid_or_absent_lineage_does_not_hide_primary_sessions() {
        let state = crate::test_support::temp_dir("invalid-lineage");
        std::fs::create_dir_all(state.join("transcripts")).unwrap();
        for (tab, header) in [
            ("missing", ""),
            (
                "broken",
                r#"{"kind":"session_lineage","parent_conversation_id":"#,
            ),
            (
                "empty",
                r#"{"kind":"session_lineage","parent_conversation_id":" ","role":"reviewer"}"#,
            ),
            (
                "wrong",
                r#"{"kind":"session_lineage","parent_conversation_id":42}"#,
            ),
        ] {
            std::fs::write(
                morpheus_transcript_path(&state, "host", tab),
                format!("{header}\n{{\"role\":\"user\",\"text\":\"ordinary prompt\"}}\n"),
            )
            .unwrap();
            assert_eq!(inherited_session_root(&state, "host", tab), None);
        }
        let rows = discover_resumable_sessions_in(&state, "host", &state);
        assert_eq!(rows.len(), 4);
        for row in rows {
            assert!(!row.is_child && row.lineage.is_none(), "{row:?}");
            assert_eq!(row.title, "ordinary prompt");
            assert_eq!(row.turns, 1);
        }
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn indexes_visual_transcripts_and_classifies_children() {
        let root = crate::test_support::temp_dir("child-sessions");
        std::fs::create_dir_all(root.join("logs")).unwrap();
        for tab in ["main", "main-reviewer"] {
            std::fs::write(root.join(format!("logs/host-{tab}.jsonl")), "{}\n").unwrap();
        }
        append_morpheus_transcript_turn(
            &root,
            "host",
            "main",
            PreviewRole::User,
            None,
            "design scheduler",
        )
        .unwrap();
        let codex = root.join(".codex/sessions");
        std::fs::create_dir_all(&codex).unwrap();
        let meta = serde_json::json!({"type":"session_meta", "payload":{"instructions":"x".repeat(10000), "source":{"subagent":{"thread_spawn":{}}}}});
        std::fs::write(codex.join("worker.jsonl"), meta.to_string()).unwrap();
        let rows = discover_resumable_sessions_in(&root, "host", &root);
        assert_eq!(rows.len(), 3);
        for row in rows {
            assert_eq!(row.is_child, row.id != "main");
            if row.id == "main" {
                assert!(row.title.contains("scheduler"));
                assert!(session_contains(&row.search_path(), "scheduler", 4096));
            }
        }
    }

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
        let recent_texts: Vec<&str> = packet
            .recent_messages
            .iter()
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(
            recent_texts,
            vec![
                "Implement universal resume exactly as specified.",
                "Working on it.",
                "Never edit morpheus-core or its lockfile.",
            ],
            "the handoff carries the trailing turns verbatim, including assistant replies"
        );
        assert_eq!(packet.recent_messages[1].role, "assistant");
        let block = packet.render_prompt_block(Some("/tmp/pi.jsonl"));
        assert!(block.contains("Working on it."));
        let receipt = packet
            .packet_receipt
            .clone()
            .expect("resume persists a reference document");
        let stored = String::from_utf8_lossy(
            &engine
                .read_handle(&receipt)
                .expect("packet reference is readable"),
        )
        .into_owned();
        assert!(stored.contains("Working on it."));
        assert!(stored.contains("Never edit morpheus-core"));
        assert!(block.contains(&format!("packet reference: {receipt}")));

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
        assert_eq!(agy.acp_session_id("agy", None), Some(conversation));
        assert_eq!(agy.acp_session_id("reasonix", None), None);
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
        let modified =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(unix_ms);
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
        stream_resumable_sessions(&workspace, "host", Some(&home), None, |session| {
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
        assert!(all
            .windows(2)
            .all(|pair| pair[0].updated_unix_ms > pair[1].updated_unix_ms));
        assert_eq!(
            all.iter()
                .map(|session| session.path.clone())
                .collect::<Vec<_>>(),
            vec![tab, newest, middle, oldest]
        );

        let mut seen = Vec::new();
        stream_resumable_sessions(&workspace, "host", Some(&home), None, |session| {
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

    #[test]
    fn conversation_preview_extracts_user_and_assistant_across_all_dialects() {
        let root = crate::test_support::temp_dir("sessions-preview");

        // Agy: USER_INPUT + multiple PLANNER_RESPONSE steps coalesced into one turn.
        let agy_path = root.join("agy.jsonl");
        std::fs::write(
            &agy_path,
            concat!(
                "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>\\nFix streaming lag.\\n</USER_REQUEST>\\n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"thinking\":\"internal\",\"content\":\"Inspecting tui.rs now.\"}\n",
                "{\"type\":\"GENERIC\",\"content\":\"tool output\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Found the bug and fixed it.\"}\n",
                "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>\\nNow add resume preview.\\n</USER_REQUEST>\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Added visual preview!\"}\n",
            ),
        )
        .unwrap();
        let agy = extract_conversation_preview(&agy_path, SessionSource::Agy, 10, 600).unwrap();
        assert_eq!(agy.total_messages, 4);
        assert!(!agy.truncated);
        assert_eq!(agy.messages[0].role, PreviewRole::User);
        assert_eq!(agy.messages[0].text, "Fix streaming lag.");
        assert_eq!(agy.messages[1].role, PreviewRole::Assistant);
        assert!(agy.messages[1].text.contains("Inspecting tui.rs now."));
        assert!(agy.messages[1].text.contains("Found the bug and fixed it."));
        assert_eq!(agy.messages[3].text, "Added visual preview!");

        // Claude: skips thinking and tool_use blocks, keeps text turns.
        let claude_path = root.join("claude.jsonl");
        std::fs::write(
            &claude_path,
            concat!(
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Check tests\"}}\n",
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"hmm\"},{\"type\":\"tool_use\",\"name\":\"Bash\"}]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"All 95 tests pass.\"}]}}\n",
            ),
        )
        .unwrap();
        let claude =
            extract_conversation_preview(&claude_path, SessionSource::Claude, 10, 600).unwrap();
        assert_eq!(claude.total_messages, 2);
        assert_eq!(claude.messages[0].text, "Check tests");
        assert_eq!(claude.messages[1].role, PreviewRole::Assistant);
        assert_eq!(claude.messages[1].text, "All 95 tests pass.");

        // Codex: skips environment_context, keeps input_text + output_text.
        let codex_path = root.join("codex.jsonl");
        std::fs::write(
            &codex_path,
            concat!(
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"<environment_context>cwd</environment_context>\"}]}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Build release\"}]}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Built cleanly.\"}]}}\n",
            ),
        )
        .unwrap();
        let codex =
            extract_conversation_preview(&codex_path, SessionSource::Codex, 10, 600).unwrap();
        assert_eq!(codex.total_messages, 2);
        assert_eq!(codex.messages[0].text, "Build release");
        assert_eq!(codex.messages[1].text, "Built cleanly.");

        // Pi: skips toolCall/thinking, keeps text.
        let pi_path = root.join("pi.jsonl");
        std::fs::write(
            &pi_path,
            concat!(
                "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Run check\"}]}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"toolCall\",\"name\":\"bash\"},{\"type\":\"text\",\"text\":\"Check OK\"}]}}\n",
            ),
        )
        .unwrap();
        let pi = extract_conversation_preview(&pi_path, SessionSource::Pi, 10, 600).unwrap();
        assert_eq!(pi.total_messages, 2);
        assert_eq!(pi.messages[1].text, "Check OK");

        // Reasonix: plain role/content rows.
        let reasonix_path = root.join("reasonix.jsonl");
        std::fs::write(
            &reasonix_path,
            concat!(
                "{\"role\":\"user\",\"content\":\"Explain cache\"}\n",
                "{\"role\":\"assistant\",\"content\":\"It uses a HashMap.\"}\n",
            ),
        )
        .unwrap();
        let reasonix =
            extract_conversation_preview(&reasonix_path, SessionSource::Reasonix, 10, 600).unwrap();
        assert_eq!(reasonix.total_messages, 2);
        assert_eq!(reasonix.messages[1].text, "It uses a HashMap.");

        // Morpheus tab companion transcript + bounded tail truncation.
        let state_dir = root.join("state");
        std::fs::create_dir_all(state_dir.join("logs")).unwrap();
        let ledger_path = state_dir.join("logs").join("host-main.jsonl");
        std::fs::write(&ledger_path, "{\"kind\":\"RequestShaped\"}\n").unwrap();
        for i in 1..=5 {
            append_morpheus_transcript_turn(
                &state_dir,
                "host",
                "main",
                PreviewRole::User,
                None,
                &format!("user turn {i}"),
            )
            .unwrap();
            append_morpheus_transcript_turn(
                &state_dir,
                "host",
                "main",
                PreviewRole::Assistant,
                Some("agy"),
                &format!("assistant reply {i}"),
            )
            .unwrap();
        }
        let morpheus =
            extract_conversation_preview(&ledger_path, SessionSource::MorpheusTab, 4, 200).unwrap();
        assert_eq!(morpheus.total_messages, 10);
        assert!(morpheus.truncated);
        assert_eq!(morpheus.messages.len(), 4);
        assert_eq!(morpheus.messages[0].text, "user turn 4");
        assert_eq!(morpheus.messages[3].text, "assistant reply 5");
        assert_eq!(morpheus.messages[3].label.as_deref(), Some("agy"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn full_conversation_replay_preserves_untruncated_text_tools_errors_and_dialects() {
        let root = crate::test_support::temp_dir("sessions-full-replay");

        // 1. Agy: prefers sibling `transcript_full.jsonl`, keeps >2000 char replies
        //    untruncated, extracts `tool_calls`, and formats model/token footer.
        let agy_dir = root.join("agy");
        std::fs::create_dir_all(&agy_dir).unwrap();
        let agy_compact = agy_dir.join("transcript.jsonl");
        let agy_full = agy_dir.join("transcript_full.jsonl");
        let long_reply = "A".repeat(2500);
        std::fs::write(
            &agy_compact,
            "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Full test</USER_REQUEST>\"}\n\
             {\"type\":\"PLANNER_RESPONSE\",\"content\":\"truncated\",\"truncated_fields\":[\"content\"]}\n",
        )
        .unwrap();
        std::fs::write(
            &agy_full,
            format!(
                "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Full test</USER_REQUEST>\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":12000,\"output_tokens\":450,\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"CommandLine\":\"cargo test\"}}}}]}}\n\
                 {{\"type\":\"GENERIC\",\"content\":\"huge ignored output\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\"output_tokens\":200,\"content\":\"{long_reply}\"}}\n"
            ),
        )
        .unwrap();
        let agy = extract_conversation_replay(&agy_compact, SessionSource::Agy).unwrap();
        assert_eq!(agy.total_messages, 2);
        assert_eq!(agy.total_tools, 1);
        assert!(!agy.truncated);
        assert_eq!(
            agy.messages[1].text.len(),
            2500,
            "full reply is never truncated"
        );
        assert_eq!(agy.messages[1].tools[0].tool, "run_command");
        assert_eq!(agy.messages[1].tools[0].summary, "cargo test");
        assert!(agy.messages[1]
            .footer
            .as_deref()
            .unwrap_or("")
            .contains("gemini-4-neon-high"));

        // 2. Claude: extracts tool_use + backfills is_error from user tool_result without splitting turn.
        let claude_path = root.join("claude.jsonl");
        std::fs::write(
            &claude_path,
            concat!(
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Run checks\"}}\n",
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"Bash\",\"input\":{\"command\":\"cargo check\"}}]}}\n",
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"tu_1\",\"is_error\":true,\"content\":\"failed\"}]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[{\"type\":\"text\",\"text\":\"Check failed on line 12.\"}]}}\n",
            ),
        )
        .unwrap();
        let claude = extract_conversation_replay(&claude_path, SessionSource::Claude).unwrap();
        assert_eq!(claude.total_messages, 2);
        assert_eq!(claude.total_tools, 1);
        assert!(claude.messages[1].tools[0].is_error);
        assert_eq!(claude.messages[1].tools[0].tool, "Bash");
        assert_eq!(claude.messages[1].tools[0].summary, "cargo check");
        assert_eq!(claude.messages[1].text, "Check failed on line 12.");

        // 3. Codex: extracts turn_context model + custom_tool_call + function_call.
        let codex_path = root.join("codex.jsonl");
        std::fs::write(
            &codex_path,
            concat!(
                "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.2-codex\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Inspect repo\"}]}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"call_id\":\"c1\",\"name\":\"exec\",\"input\":\"ls -la\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call_output\",\"call_id\":\"c1\",\"status\":\"error\",\"output\":\"err\"}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Done inspecting.\"}]}}\n",
            ),
        )
        .unwrap();
        let codex = extract_conversation_replay(&codex_path, SessionSource::Codex).unwrap();
        assert_eq!(codex.total_messages, 2);
        assert_eq!(codex.total_tools, 1);
        assert!(codex.messages[1].tools[0].is_error);
        assert_eq!(codex.messages[1].model.as_deref(), Some("gpt-5.2-codex"));

        // 4. Pi: extracts toolCall + isError from toolResult.
        let pi_path = root.join("pi.jsonl");
        std::fs::write(
            &pi_path,
            concat!(
                "{\"type\":\"model_change\",\"modelId\":\"deepseek-v4-flash\"}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Test pi\"}]}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"toolCall\",\"id\":\"p1\",\"name\":\"bash\",\"arguments\":{\"command\":\"git status\"}},{\"type\":\"text\",\"text\":\"Clean tree.\"}]}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"toolResult\",\"toolCallId\":\"p1\",\"isError\":false}}\n",
            ),
        )
        .unwrap();
        let pi = extract_conversation_replay(&pi_path, SessionSource::Pi).unwrap();
        assert_eq!(pi.total_messages, 2);
        assert_eq!(pi.total_tools, 1);
        assert!(!pi.messages[1].tools[0].is_error);
        assert_eq!(pi.messages[1].tools[0].summary, "git status");

        // 5. Reasonix `.events.jsonl`: supports `replace` + `append` and tool duration/exitCode.
        let rx_path = root.join("reasonix.events.jsonl");
        std::fs::write(
            &rx_path,
            concat!(
                "{\"type\":\"replace\",\"messages\":[{\"role\":\"user\",\"content\":\"Check build\"}]}\n",
                "{\"type\":\"append\",\"messages\":[{\"role\":\"assistant\",\"modelRef\":\"p/deepseek-flash\",\"workDurationMs\":1500,\"content\":\"Checking\",\"tool_calls\":[{\"id\":\"r1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"cargo check\\\"}\"}]},{\"role\":\"tool\",\"tool_call_id\":\"r1\",\"tool_execution\":{\"exitCode\":1,\"durationMs\":320}}]}\n",
            ),
        )
        .unwrap();
        let rx = extract_conversation_replay(&rx_path, SessionSource::Reasonix).unwrap();
        assert_eq!(rx.total_messages, 2);
        assert_eq!(rx.total_tools, 1);
        assert!(rx.messages[1].tools[0].is_error);
        assert_eq!(rx.messages[1].tools[0].duration_ms, Some(320));
        assert_eq!(rx.messages[1].model.as_deref(), Some("deepseek-flash"));

        // 6. Morpheus rich transcript preserves tools and footer losslessly.
        let state_dir = root.join("state");
        std::fs::create_dir_all(state_dir.join("logs")).unwrap();
        let ledger_path = state_dir.join("logs").join("host-main.jsonl");
        std::fs::write(&ledger_path, "{\"kind\":\"RequestShaped\"}\n").unwrap();
        append_morpheus_transcript_turn_rich(
            &state_dir,
            "host",
            "main",
            PreviewRole::User,
            None,
            "Ship full replay",
            &[],
            None,
            None,
        )
        .unwrap();
        append_morpheus_transcript_turn_rich(
            &state_dir,
            "host",
            "main",
            PreviewRole::Assistant,
            Some("claude"),
            "Shipped!",
            &[ReplayToolCall {
                tool: "Edit".into(),
                summary: "tui.rs".into(),
                is_error: false,
                duration_ms: Some(42),
            }],
            Some("claude-opus-5-5 · 1 tool · 1.2s"),
            Some("checked the edge case"),
        )
        .unwrap();
        let m = extract_conversation_replay(&ledger_path, SessionSource::MorpheusTab).unwrap();
        assert_eq!(m.total_messages, 2);
        assert_eq!(m.total_tools, 1);
        assert_eq!(m.messages[1].tools[0].tool, "Edit");
        assert_eq!(
            m.messages[1].footer.as_deref(),
            Some("claude-opus-5-5 · 1 tool · 1.2s")
        );
        assert_eq!(
            m.messages[1].thought.as_deref(),
            Some("checked the edge case"),
            "the reasoning stream survives the transcript round trip"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_transcript_appends_keep_every_line_parseable() {
        let root = crate::test_support::temp_dir("morpheus-transcript-race");
        let state_dir = root.join("state");
        let mut handles = Vec::new();
        for worker in 0..8 {
            let state_dir = state_dir.clone();
            handles.push(std::thread::spawn(move || {
                for n in 0..25 {
                    // Long rows make an unlocked write interleave in practice.
                    let text = format!("worker {worker} row {n} ").repeat(120);
                    append_morpheus_transcript_turn_rich(
                        &state_dir,
                        "host",
                        "race",
                        if n % 2 == 0 {
                            PreviewRole::User
                        } else {
                            PreviewRole::Assistant
                        },
                        Some("test"),
                        &text,
                        &[],
                        None,
                        None,
                    )
                    .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let path = morpheus_transcript_path(&state_dir, "host", "race");
        let body = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = body
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert_eq!(lines.len(), 8 * 25);
        for line in lines {
            serde_json::from_str::<PreviewMessage>(line)
                .expect("every transcript row must remain parseable");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn head_scan_skips_oversized_meta_records_and_still_finds_the_first_prompt() {
        let root = crate::test_support::temp_dir("sessions-codex-head");
        let home = root.join("home");
        let file = home
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("09")
            .join("rollout-2026-12-09T23-08-22-01a25e23.jsonl");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        // Codex writes an 18 KB `session_meta` line first and interleaves large
        // developer blobs before the prompt. A fixed head window that stops at
        // the first oversized line titles every codex session
        // `<uuid> (no user messages)`.
        let padding = "x".repeat(18 * 1024);
        let text = [
            format!(r#"{{"type":"session_meta","payload":{{"id":"abc","blob":"{padding}"}}}}"#),
            format!(r#"{{"type":"response_item","payload":{{"type":"additional_tools","role":"developer","blob":"{padding}"}}}}"#),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/tmp</cwd>\n</environment_context>"}]}}"#.to_string(),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Make the resume picker find a conversation by what was said inside it."}]}}"#.to_string(),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"And never title a session with its uuid."}]}}"#.to_string(),
        ]
        .join("\n")
            + "\n";
        std::fs::write(&file, text).unwrap();

        let workspace = root.join("workspace");
        let sessions = discover_resumable_sessions_in(&workspace, "host", &home);
        let codex = sessions
            .iter()
            .find(|session| session.source == SessionSource::Codex)
            .expect("codex session discovered");

        assert!(
            !codex.title.contains("no user messages"),
            "oversized records must not hide the first prompt: {}",
            codex.title
        );
        assert_eq!(codex.turns, 2, "environment context is not a user turn");
        assert!(codex.title.contains("resume picker"));
        assert!(
            codex
                .excerpt
                .contains("never title a session with its uuid"),
            "excerpt carries the most recent user turn: {}",
            codex.excerpt
        );
    }

    #[test]
    fn discovers_qwen_code_sessions_and_replays_parts_tool_calls() {
        let root = crate::test_support::temp_dir("sessions-qwen");
        let workspace = root.join("workspace");
        let home = root.join("home");
        let path = home
            .join(".qwen")
            .join("projects")
            .join("-tmp-project")
            .join("chats")
            .join("qwen-sess-1.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let rows = [
            r#"{"type":"system","subtype":"ui_telemetry","systemPayload":{"uiEvent":{"model":"coder-model"}}}"#,
            r#"{"type":"user","sessionId":"qwen-sess-1","message":{"role":"user","parts":[{"text":"Summarize the qwen routine."}]}}"#,
            r#"{"type":"assistant","sessionId":"qwen-sess-1","model":"coder-model","message":{"role":"model","parts":[{"text":"Reading it now."},{"text":"Then I will report."}]}}"#,
            r#"{"type":"assistant","sessionId":"qwen-sess-1","model":"coder-model","message":{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"read_file","args":{"file_path":"README.md"}}}]}}"#,
            r#"{"type":"tool_result","sessionId":"qwen-sess-1","message":{"role":"user","parts":[{"functionResponse":{"id":"call_1","name":"read_file","response":{"error":"denied"}}}]},"toolCallResult":{"callId":"call_1","status":"error","resultDisplay":"denied"}}"#,
            r#"{"type":"user","sessionId":"qwen-sess-1","message":{"role":"user","parts":[{"text":"Keep foreign sessions read-only."}]}}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(&path, &rows).unwrap();

        let sessions = discover_resumable_sessions_in(&workspace, "host", &home);
        let qwen = sessions
            .iter()
            .find(|session| session.source == SessionSource::Qwen)
            .expect("qwen-code session was discovered");
        assert_eq!(qwen.id, "qwen-sess-1");
        assert_eq!(qwen.full_label(), "qwen-code/qwen-sess-1");
        assert_eq!(qwen.turns, 2, "tool results are not user turns");
        assert!(qwen.title.contains("Summarize the qwen routine."));
        assert!(qwen.title.contains("Keep foreign sessions read-only."));

        let intent = extract_verbatim_intent(&qwen.path, SessionSource::Qwen).unwrap();
        assert!(intent.contains("Summarize the qwen routine."));
        assert!(intent.contains("Keep foreign sessions read-only."));

        let preview =
            extract_conversation_preview(&qwen.path, SessionSource::Qwen, 10, 600).unwrap();
        assert!(preview
            .messages
            .iter()
            .any(|message| message.text.contains("Reading it now.")));

        let replay = extract_conversation_replay(&qwen.path, SessionSource::Qwen).unwrap();
        let tool = replay
            .messages
            .iter()
            .flat_map(|message| &message.tools)
            .find(|tool| tool.tool == "read_file")
            .expect("read_file tool call is replayed");
        assert!(tool.is_error);
        assert_eq!(
            replay
                .messages
                .iter()
                .filter(|message| message.role == PreviewRole::User)
                .count(),
            2
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn streaming_content_search_covers_large_files_and_honours_cancellation() {
        let root = crate::test_support::temp_dir("sessions-stream-search");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("large.jsonl");
        let filler = "z".repeat(1_024);
        let mut text = String::new();
        text.push_str("{\"role\":\"user\",\"text\":\"OPENING-LARGE-MARKER-AAA\"}\n");
        for index in 0..300 {
            text.push_str(&format!(
                "{{\"role\":\"assistant\",\"text\":\"filler-{index:04}-{filler}\"}}\n"
            ));
        }
        text.push_str("{\"role\":\"assistant\",\"text\":\"MIDDLE-LARGE-MARKER-BBB\"}\n");
        for index in 0..300 {
            text.push_str(&format!(
                "{{\"role\":\"assistant\",\"text\":\"filler-{index:04}-{filler}\"}}\n"
            ));
        }
        text.push_str("{\"role\":\"assistant\",\"text\":\"FINAL-LARGE-MARKER-CCC\"}\n");
        std::fs::write(&path, &text).unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(len > 600 * 1024, "fixture exceeds the old 256 KiB cap");

        let never = AtomicBool::new(false);
        for needle in [
            "OPENING-LARGE-MARKER-AAA",
            "MIDDLE-LARGE-MARKER-BBB",
            "FINAL-LARGE-MARKER-CCC",
        ] {
            let outcome = search_session_content(&path, needle, &never);
            assert!(outcome.matched, "{needle} must be reachable");
            assert!(outcome.complete && !outcome.cancelled && !outcome.read_error);
            assert!(outcome.scanned_bytes <= len);
        }

        // A needle split across the 64 KiB chunk boundary must still match.
        let boundary = root.join("boundary.txt");
        let mut bytes = vec![b'.'; SEARCH_CHUNK_BYTES * 2];
        let marker = b"BOUNDARY-SPLIT-MARKER";
        let start = SEARCH_CHUNK_BYTES - 8;
        bytes[start..start + marker.len()].copy_from_slice(marker);
        std::fs::write(&boundary, &bytes).unwrap();
        assert!(search_session_content(&boundary, "boundary-split-marker", &never).matched);

        // Pre-set cancellation returns promptly without claiming completeness.
        let cancelled = AtomicBool::new(true);
        let outcome = search_session_content(&path, "FINAL-LARGE-MARKER-CCC", &cancelled);
        assert!(outcome.cancelled);
        assert!(!outcome.complete);
        assert!(!outcome.matched);

        let missing = search_session_content(&root.join("absent.jsonl"), "x", &never);
        assert!(missing.read_error && !missing.complete);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn excerpt_keeps_the_latest_oversized_user_message() {
        let root = crate::test_support::temp_dir("sessions-excerpt-latest");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("latest.jsonl");
        let marker = "LATEST-USER-MARKER-ZZZ-7104";
        let mut latest = String::from("latest request context: ");
        latest.push_str(&"y".repeat(40 * 1024));
        latest.push(' ');
        latest.push_str(marker);
        let rows = [
            r#"{"type":"user","message":{"role":"user","content":"older request alpha"}}"#.to_string(),
            format!(
                "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":\"{}\"}}}}",
                "long trailing assistant output ".repeat(2_000)
            ),
            format!(
                "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":{}}}}}",
                serde_json::to_string(&latest).unwrap()
            ),
            format!(
                "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":\"{}\"}}}}",
                "z".repeat(40 * 1024)
            ),
        ];
        std::fs::write(&path, rows.join("\n") + "\n").unwrap();

        let excerpt = scan_session_tail(&path, &SessionSource::Claude).expect("excerpt");
        assert!(
            excerpt.contains(marker),
            "the newest user message must survive; got {excerpt:?}"
        );
        assert!(
            excerpt.ends_with(marker),
            "a truncated newest message keeps its tail; got {excerpt:?}"
        );
        assert!(excerpt.chars().count() <= MAX_EXCERPT_CHARS);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn large_single_record_excerpt_keeps_its_tail() {
        let root = crate::test_support::temp_dir("sessions-excerpt-oversized");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("huge.jsonl");
        let marker = "LARGE-TAIL-MARKER-9999";
        // Larger than the old 16 KiB tail window, still inside the bounded
        // reverse-scan budget.
        let mut content = "q".repeat(128 * 1024);
        content.push(' ');
        content.push_str(marker);
        let row = format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":{}}}}}",
            serde_json::to_string(&content).unwrap()
        );
        std::fs::write(&path, row + "\n").unwrap();

        let excerpt = scan_session_tail(&path, &SessionSource::Claude).expect("excerpt");
        assert!(
            excerpt.contains(marker),
            "a single oversized user record keeps its newest tail; got {excerpt:?}"
        );
        assert!(excerpt.chars().count() <= MAX_EXCERPT_CHARS);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_resolution_and_search_ignore_recency_and_report_limits() {
        let root = crate::test_support::temp_dir("sessions-resolution");
        let state = root.join("state");
        let home = root.join("home");
        let project = home.join(".claude").join("projects").join("bulk");
        let subagents = project.join("subagents");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&subagents).unwrap();

        let primary = project.join("oldest-primary.jsonl");
        std::fs::write(
            &primary,
            "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"OLDEST-PRIMARY-UNIQUE-TEXT\"}}\n",
        )
        .unwrap();
        set_mtime(&primary, 1_000);
        for index in 0..300 {
            let path = subagents.join(format!("side-{index:03}.jsonl"));
            std::fs::write(
                &path,
                format!(
                    "{{\"type\":\"user\",\"isSidechain\":true,\"message\":{{\"role\":\"user\",\"content\":\"SIDECHAIN-{index:03}\"}}}}\n"
                ),
            )
            .unwrap();
            set_mtime(&path, 2_000 + index as u64);
        }

        match resolve_resumable_session_in(&state, "host", Some(&home), "oldest-primary") {
            SessionResolution::Found(session) => {
                assert_eq!(session.id, "oldest-primary");
                assert_eq!(session.updated_unix_ms, 1_000);
            }
            other => panic!("oldest primary must resolve by exact id: {other:?}"),
        }

        let query = SessionSearchQuery {
            text: Some("OLDEST-PRIMARY-UNIQUE-TEXT".into()),
            include_children: false,
            harness: None,
        };
        let never = AtomicBool::new(false);
        let report = search_resumable_sessions_in(&state, "host", Some(&home), &query, 50, &never);
        assert!(report.complete(), "full walk is complete");
        assert_eq!(report.sessions.len(), 1);
        assert_eq!(report.sessions[0].id, "oldest-primary");
        assert!(report.scanned >= 301);

        let limited_query = SessionSearchQuery {
            text: Some("SIDECHAIN".into()),
            include_children: true,
            harness: None,
        };
        let limited =
            search_resumable_sessions_in(&state, "host", Some(&home), &limited_query, 1, &never);
        assert_eq!(limited.sessions.len(), 1);
        assert_eq!(limited.stop, Some(SessionSearchStop::Limit));
        assert!(!limited.complete());
        assert_eq!(limited.stop_reason(), Some("limit"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn thousands_of_primaries_and_hundreds_of_children_stay_separated_and_searchable() {
        let root = crate::test_support::temp_dir("sessions-scale");
        let state = root.join("state");
        let home = root.join("home");
        let logs = state.join("logs");
        let transcripts = state.join("transcripts");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        const PRIMARIES: usize = 2_000;
        const CHILDREN: usize = 300;
        let ledger_row = serde_json::json!({
            "seq": 1,
            "kind": "RequestShaped",
            "request_id": "req_fixture",
            "harness": "morpheus"
        });
        for index in 0..PRIMARIES {
            let tab = format!("primary-{index:04}");
            std::fs::write(
                logs.join(format!("host-{tab}.jsonl")),
                format!("{ledger_row}\n"),
            )
            .unwrap();
            let transcript = serde_json::json!({
                "role": "user",
                "text": format!("PRIMARY-TOPIC-{index:04} please investigate the authentication bug")
            });
            std::fs::write(
                transcripts.join(format!("host-{tab}.jsonl")),
                format!("{transcript}\n"),
            )
            .unwrap();
        }
        // Children are newest on disk: if the default listing ignored lineage,
        // they would fill the picker's first screen.
        for index in 0..CHILDREN {
            let tab = format!("child-{index:03}-implementer");
            std::fs::write(
                logs.join(format!("host-{tab}.jsonl")),
                format!("{ledger_row}\n"),
            )
            .unwrap();
            let transcript = serde_json::json!({
                "role": "user",
                "text": format!("CHILD-ONLY-{index:03} [MORPHEUS IMPLEMENTER] delegated task")
            });
            std::fs::write(
                transcripts.join(format!("host-{tab}.jsonl")),
                format!("{transcript}\n"),
            )
            .unwrap();
        }
        // One primary carries a phrase only deep content search will find.
        let needle_tab = "primary-needle";
        std::fs::write(
            logs.join(format!("host-{needle_tab}.jsonl")),
            format!("{ledger_row}\n"),
        )
        .unwrap();
        std::fs::write(
            transcripts.join(format!("host-{needle_tab}.jsonl")),
            "{\"role\":\"user\",\"text\":\"DEEP-NEEDLE-PHRASE-8891\"}\n",
        )
        .unwrap();

        let started = std::time::Instant::now();
        let mut all = Vec::with_capacity(PRIMARIES + CHILDREN + 1);
        stream_resumable_sessions(&state, "host", Some(&home), None, |session| {
            all.push(session);
            true
        });
        let elapsed = started.elapsed();

        let primaries: Vec<&ResumableSession> = all.iter().filter(|s| !s.is_child).collect();
        let children: Vec<&ResumableSession> = all.iter().filter(|s| s.is_child).collect();
        assert_eq!(
            primaries.len(),
            PRIMARIES + 1,
            "every primary is discoverable"
        );
        assert_eq!(children.len(), CHILDREN, "every child is discoverable");
        // The default picker listing filters children; the first screen is
        // primaries only and the newest child never displaces one.
        let default_listing: Vec<&&ResumableSession> =
            primaries.iter().filter(|s| !s.is_child).collect();
        assert!(
            default_listing
                .iter()
                .any(|s| s.title.contains("PRIMARY-TOPIC-1999")),
            "the newest primary must survive into the default listing"
        );
        assert!(
            default_listing
                .iter()
                .all(|s| !s.title.contains("CHILD-ONLY")),
            "children must not appear in the default listing"
        );
        assert!(
            !default_listing
                .iter()
                .position(|s| s.title.contains("CHILD-ONLY"))
                .is_some(),
            "no child may occupy a default row"
        );
        // Explicit content search reaches both a primary and a child, and the
        // child remains labelled as a child.
        let needle = all
            .iter()
            .find(|s| s.id == needle_tab)
            .expect("needle primary discovered");
        assert!(session_contains(
            &needle.search_path(),
            "DEEP-NEEDLE-PHRASE-8891",
            1024 * 1024
        ));
        assert!(children.iter().any(|s| s.title.contains("CHILD-ONLY-000")));
        // Discovery is bounded work per file: this is a regression guard against
        // a full-file read or a quadratic scan, not a machine-speed claim.
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "discovery of {} sessions took {elapsed:?}",
            all.len()
        );
        eprintln!(
            "discovered {} sessions ({} primaries, {} children) in {elapsed:?}",
            all.len(),
            primaries.len(),
            children.len()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delegated_tab_names_require_a_parent_and_role_suffix() {
        for label in [
            "main-reviewer",
            "main-implementer-1",
            "plan-s2-verifier",
            "main-implementer-02",
            "main-verifier-s1",
            "main-implementer-step1",
            "old-primary-implementer-00",
        ] {
            assert!(is_delegated_tab_name(label), "{label} is delegated");
        }
        for label in [
            "reviewer-notes",
            "verifier-ui-design",
            "reviewer",
            "implementer",
            "verifier",
            "main",
            "reviewer-dashboard",
            "user-verifier-ui",
            "main-reviewer-notes",
        ] {
            assert!(!is_delegated_tab_name(label), "{label} is user-owned");
        }
    }

    #[test]
    fn delegated_preamble_requires_turn_start_framing() {
        for text in [
            "[MORPHEUS IMPLEMENTER] do the task",
            "You are a subagent. Read the plan.",
            "  you are the delegated worker: fix it",
            "Delegated worker task: verify the slice",
        ] {
            assert!(is_delegated_preamble(text), "{text:?} is a preamble");
        }
        for text in [
            "what does 'you are a subagent' mean?",
            "please explain 'you are a delegated worker'",
            "I said you are a subagent earlier",
        ] {
            assert!(!is_delegated_preamble(text), "{text:?} is a quote");
        }
    }

    #[test]
    fn agy_extract_verbatim_intent_prefers_transcript_full_over_compacted() {
        let root = crate::test_support::temp_dir("agy-compacted-intent");
        let state = root.join("state");
        let home = root.join("home");
        let agy_dir =
            home.join(".gemini/antigravity-cli/brain/compacted-42/.system_generated/logs");
        std::fs::create_dir_all(&agy_dir).unwrap();
        let compact = agy_dir.join("transcript.jsonl");
        let full = agy_dir.join("transcript_full.jsonl");

        std::fs::write(
            &compact,
            concat!(
                "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>[truncated]</USER_REQUEST>\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"[truncated]\"}\n",
            ),
        )
        .unwrap();
        std::fs::write(
            &full,
            concat!(
                "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Deploy the zero-downtime migration with rollback token ZETA-99.</USER_REQUEST>\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Migration plan ready with token ZETA-99.\"}\n",
            ),
        )
        .unwrap();

        let intent = extract_verbatim_intent(&compact, SessionSource::Agy).unwrap();
        assert!(
            intent.contains("Deploy the zero-downtime migration with rollback token ZETA-99."),
            "expected full user intent, got: {intent:?}"
        );
        assert!(
            !intent.contains("[truncated]"),
            "compacted placeholder leaked into intent: {intent:?}"
        );

        let sessions = discover_resumable_sessions_in(&state, "host", &home);
        let agy = sessions
            .iter()
            .find(|s| s.source == SessionSource::Agy && s.id == "compacted-42")
            .expect("discovered agy session");
        let engine = MorpheusEngine::open(&state, "host", "main").unwrap();
        let packet = resume_foreign_session(&engine, agy, "reasonix").unwrap();
        assert!(
            packet.verbatim_user_intent_and_rules.contains("ZETA-99"),
            "missing full intent in sealed packet: {:?}",
            packet.verbatim_user_intent_and_rules
        );
        assert!(
            !packet
                .verbatim_user_intent_and_rules
                .contains("[truncated]"),
            "compacted marker leaked into sealed packet: {:?}",
            packet.verbatim_user_intent_and_rules
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_morpheus_tab_migrates_transcript_and_ledger_preserving_chain_and_removing_ghost() {
        use crate::ledger::{LedgerRow, SightLedger};

        let state = crate::test_support::temp_dir("rename-tab-full");
        let home = crate::test_support::temp_dir("rename-tab-home");

        let ledger = SightLedger::open(state.join("logs"), "host", "alpha").unwrap();
        ledger
            .append(LedgerRow::response_observed("r1", "claude", 1))
            .unwrap();
        ledger
            .append(LedgerRow::response_observed("r2", "claude", 2))
            .unwrap();
        assert!(ledger.verify_chain().unwrap().verified);

        append_morpheus_transcript_message(
            &state,
            "host",
            "alpha",
            PreviewMessage {
                role: PreviewRole::User,
                label: None,
                acp_session_id: None,
                text: "turn one".into(),
                tools: Vec::new(),
                model: None,
                footer: None,
                thought: None,
            },
        )
        .unwrap();
        append_morpheus_transcript_message(
            &state,
            "host",
            "alpha",
            PreviewMessage {
                role: PreviewRole::Assistant,
                label: Some("agy".into()),
                acp_session_id: Some("acp-session-1".into()),
                text: "reply one".into(),
                tools: Vec::new(),
                model: None,
                footer: Some("done".into()),
                thought: None,
            },
        )
        .unwrap();

        let report = rename_morpheus_tab(&state, "host", "alpha", "beta").unwrap();
        assert_eq!(
            report,
            TabRenameReport {
                moved_transcript: true,
                moved_ledger: true,
            }
        );

        assert!(!morpheus_transcript_path(&state, "host", "alpha").exists());
        assert!(!morpheus_ledger_path(&state, "host", "alpha").exists());
        assert!(morpheus_transcript_path(&state, "host", "beta").is_file());
        assert!(morpheus_ledger_path(&state, "host", "beta").is_file());

        // Appending after rename must preserve the hash chain.
        let new_ledger = SightLedger::open(state.join("logs"), "host", "beta").unwrap();
        new_ledger
            .append(LedgerRow::response_observed("r3", "claude", 3))
            .unwrap();
        let chain = new_ledger.verify_chain().unwrap();
        assert!(chain.verified);
        assert_eq!(chain.rows, 3);

        // Replay and discovery reflect only `beta` with preserved acp_session_id.
        let replay = extract_conversation_replay(
            &morpheus_ledger_path(&state, "host", "beta"),
            SessionSource::MorpheusTab,
        )
        .unwrap();
        assert_eq!(replay.messages.len(), 2);
        assert_eq!(replay.messages[0].text, "turn one");
        assert_eq!(replay.messages[1].text, "reply one");
        assert_eq!(
            replay.messages[1].acp_session_id.as_deref(),
            Some("acp-session-1")
        );

        let discovered = discover_resumable_sessions_in(&state, "host", &home);
        assert!(
            discovered
                .iter()
                .any(|s| s.source == SessionSource::MorpheusTab && s.id == "beta"),
            "renamed tab must appear in discovery"
        );
        assert!(
            !discovered
                .iter()
                .any(|s| s.source == SessionSource::MorpheusTab && s.id == "alpha"),
            "old tab must not linger as a ghost tab in discovery"
        );

        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_morpheus_tab_validates_inputs_noop_and_fails_closed_on_collisions() {
        let state = crate::test_support::temp_dir("rename-tab-collisions");

        // Invalid path segments fail with InvalidInput.
        for bad in ["", ".", "..", "a/b", "a\\b", "../escape"] {
            let err = rename_morpheus_tab(&state, "host", "alpha", bad).unwrap_err();
            assert!(
                matches!(err, RuntimeError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput),
                "expected InvalidInput for new_tab={bad:?}, got {err:?}"
            );
            let err = rename_morpheus_tab(&state, bad, "alpha", "beta").unwrap_err();
            assert!(
                matches!(err, RuntimeError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput),
                "expected InvalidInput for host={bad:?}, got {err:?}"
            );
        }

        // No-op rename to same tab returns false/false.
        let noop = rename_morpheus_tab(&state, "host", "alpha", "alpha").unwrap();
        assert_eq!(
            noop,
            TabRenameReport {
                moved_transcript: false,
                moved_ledger: false,
            }
        );

        append_morpheus_transcript_turn(
            &state,
            "host",
            "alpha",
            PreviewRole::User,
            None,
            "alpha msg",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "taken-tx",
            PreviewRole::User,
            None,
            "taken msg",
        )
        .unwrap();

        // Collision against existing transcript fails closed and leaves both intact.
        let err = rename_morpheus_tab(&state, "host", "alpha", "taken-tx").unwrap_err();
        assert!(
            matches!(err, RuntimeError::Io(ref io) if io.kind() == std::io::ErrorKind::AlreadyExists),
            "expected AlreadyExists, got {err:?}"
        );
        assert!(morpheus_transcript_path(&state, "host", "alpha").is_file());
        assert!(
            std::fs::read_to_string(morpheus_transcript_path(&state, "host", "taken-tx"))
                .unwrap()
                .contains("taken msg")
        );

        // Collision against existing ledger fails closed even without a target transcript.
        std::fs::create_dir_all(state.join("logs")).unwrap();
        std::fs::write(morpheus_ledger_path(&state, "host", "taken-log"), "{}\n").unwrap();
        let err = rename_morpheus_tab(&state, "host", "alpha", "taken-log").unwrap_err();
        assert!(
            matches!(err, RuntimeError::Io(ref io) if io.kind() == std::io::ErrorKind::AlreadyExists),
            "expected AlreadyExists for ledger collision, got {err:?}"
        );
        assert!(morpheus_transcript_path(&state, "host", "alpha").is_file());
        assert!(!morpheus_transcript_path(&state, "host", "taken-log").exists());

        // Dangling symlink at target is still detected via symlink_metadata.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let dangling = morpheus_transcript_path(&state, "host", "dangling");
            symlink(state.join("nonexistent-target"), &dangling).unwrap();
            let err = rename_morpheus_tab(&state, "host", "alpha", "dangling").unwrap_err();
            assert!(
                matches!(err, RuntimeError::Io(ref io) if io.kind() == std::io::ErrorKind::AlreadyExists),
                "expected AlreadyExists for dangling symlink, got {err:?}"
            );
            assert!(morpheus_transcript_path(&state, "host", "alpha").is_file());
        }

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn copy_morpheus_transcript_for_fork_clears_acp_and_skips_child_lineage() {
        let state = crate::test_support::temp_dir("fork-copy");
        let home = crate::test_support::temp_dir("fork-copy-home");

        record_session_lineage(
            &state,
            "host",
            "parent-worker",
            &SessionLineage {
                parent_conversation_id: Some("parent".into()),
                agent_id: Some("parent-worker".into()),
                task_id: Some("s1".into()),
                run_id: Some("run-1".into()),
                role: Some("implementer".into()),
            },
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "parent-worker",
            PreviewRole::User,
            None,
            "implement feature X",
        )
        .unwrap();
        append_morpheus_transcript_message(
            &state,
            "host",
            "parent-worker",
            PreviewMessage {
                role: PreviewRole::Assistant,
                label: Some("agy".into()),
                acp_session_id: Some("acp-parent-99".into()),
                text: "feature X implemented".into(),
                tools: Vec::new(),
                model: None,
                footer: Some("ok".into()),
                thought: None,
            },
        )
        .unwrap();

        let copied =
            copy_morpheus_transcript_for_fork(&state, "host", "parent-worker", "user-fork")
                .unwrap();
        assert!(copied);

        let replay = extract_conversation_replay(
            &morpheus_ledger_path(&state, "host", "user-fork"),
            SessionSource::MorpheusTab,
        )
        .unwrap();
        assert_eq!(replay.messages.len(), 2);
        assert_eq!(replay.messages[0].text, "implement feature X");
        assert_eq!(replay.messages[1].text, "feature X implemented");
        assert_eq!(replay.messages[1].acp_session_id, None);
        assert!(
            inherited_session_root(&state, "host", "user-fork").is_none(),
            "forked tab must not inherit child session_lineage header"
        );

        let discovered = discover_resumable_sessions_in(&state, "host", &home);
        let fork_session = discovered
            .iter()
            .find(|s| s.source == SessionSource::MorpheusTab && s.id == "user-fork")
            .expect("forked tab discovered");
        assert!(!fork_session.is_child);

        // Parent transcript remains untouched with original acp_session_id.
        let parent_replay = extract_conversation_replay(
            &morpheus_ledger_path(&state, "host", "parent-worker"),
            SessionSource::MorpheusTab,
        )
        .unwrap();
        assert_eq!(
            parent_replay.messages[1].acp_session_id.as_deref(),
            Some("acp-parent-99")
        );

        // Re-forking onto an existing target fails closed.
        let err = copy_morpheus_transcript_for_fork(&state, "host", "parent-worker", "user-fork")
            .unwrap_err();
        assert!(
            matches!(err, RuntimeError::Io(ref io) if io.kind() == std::io::ErrorKind::AlreadyExists),
            "expected AlreadyExists, got {err:?}"
        );

        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn discovers_and_parses_omp_sessions_read_only() {
        let root = crate::test_support::temp_dir("sessions-omp");
        let home = root.join("home");
        let state = root.join("state");
        let sess_dir = home.join(".omp/agent/sessions/project-a");
        std::fs::create_dir_all(&sess_dir).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let sess_file = sess_dir.join("omp-session-1.jsonl");
        std::fs::write(
            &sess_file,
            concat!(
                "{\"type\":\"session\",\"id\":\"omp-1\"}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Inspect omp session\"}]}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Inspected cleanly.\"}]}}\n",
            ),
        )
        .unwrap();

        let sessions = discover_resumable_sessions_in(&state, "host", &home);
        let omp = sessions
            .iter()
            .find(|s| s.source == SessionSource::Omp)
            .expect("omp session discovered");
        assert_eq!(omp.source.prefix(), "omp");
        let intent = extract_verbatim_intent(&omp.path, SessionSource::Omp).unwrap();
        assert!(intent.contains("Inspect omp session"));
        let replay = extract_conversation_replay(&omp.path, SessionSource::Omp).unwrap();
        assert_eq!(replay.messages.len(), 2);
        assert_eq!(replay.messages[0].text, "Inspect omp session");
        assert_eq!(replay.messages[1].text, "Inspected cleanly.");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_attribution_clean_titles_verified_marks_and_query_filters() {
        let root = crate::test_support::temp_dir("sessions-workspace-meta");
        let repo_a = root.join("repo-alpha");
        let repo_a_sub = repo_a.join("crates/core");
        let repo_b = root.join("repo-beta");
        let state = root.join("state");
        let home = root.join("home");
        std::fs::create_dir_all(&repo_a_sub).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo_a)
            .status()
            .expect("git init repo_a")
            .success());

        let repo_a_canon = canonical_workspace_path(&repo_a);
        let repo_b_canon = canonical_workspace_path(&repo_b);

        // 1. MorpheusTab with idempotent session_meta, handoff wrapper, short confirmation, and verified marks.
        record_morpheus_session_workspace(&state, "host", "tab-a", &repo_a).unwrap();
        record_morpheus_session_workspace(&state, "host", "tab-a", &repo_a).unwrap();
        let transcript_path = morpheus_transcript_path(&state, "host", "tab-a");
        let meta_lines: Vec<String> = std::fs::read_to_string(&transcript_path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            meta_lines.len(),
            1,
            "record_morpheus_session_workspace must be idempotent"
        );

        append_morpheus_transcript_turn(
            &state,
            "host",
            "tab-a",
            PreviewRole::User,
            None,
            "[MORPHEUS HANDOFF from=claude]\nPrevious context\n---\nFix the SQLite WAL checkpoint deadlock",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "tab-a",
            PreviewRole::Assistant,
            Some("morpheus"),
            "Fixed WAL checkpoint.",
        )
        .unwrap();
        append_morpheus_transcript_turn(&state, "host", "tab-a", PreviewRole::User, None, "lgtm!")
            .unwrap();

        // Companion ledger with 2 Marked + 1 Unmarked rows.
        let ledger_path = morpheus_ledger_path(&state, "host", "tab-a");
        std::fs::create_dir_all(ledger_path.parent().unwrap()).unwrap();
        std::fs::write(
            &ledger_path,
            concat!(
                "{\"seq\":1,\"kind\":\"MarkRecorded\",\"mark_state\":\"Marked\",\"mark\":{\"claim\":\"c1\"}}\n",
                "{\"seq\":2,\"kind\":\"MarkRecorded\",\"mark_state\":\"Unmarked\",\"mark\":{\"claim\":\"c2\"}}\n",
                "{\"seq\":3,\"kind\":\"MarkRecorded\",\"mark_state\":\"Marked\",\"mark\":{\"claim\":\"c3\"}}\n",
            ),
        )
        .unwrap();

        // 2. Legacy MorpheusTab without session_meta, matched by default_tab_for_workspace.
        let legacy_tab = default_tab_for_workspace(&repo_a);
        let legacy_fork = format!("{legacy_tab}-fork1");
        append_morpheus_transcript_turn(
            &state,
            "host",
            &legacy_fork,
            PreviewRole::User,
            None,
            "Legacy tab prompt",
        )
        .unwrap();

        // 3. Codex session (oversized session_meta > 8KB) for repo_a.
        let codex_file = home.join(".codex/sessions/2026/12/codex-a.jsonl");
        std::fs::create_dir_all(codex_file.parent().unwrap()).unwrap();
        let big_instructions = "x".repeat(10 * 1024);
        std::fs::write(
            &codex_file,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{},\"instructions\":\"{big_instructions}\"}}}}\n\
                 {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"Refactor parser\"}}]}}}}\n",
                serde_json::to_string(&repo_a_canon.to_string_lossy().as_ref()).unwrap()
            ),
        )
        .unwrap();

        // 4. Claude session for repo_b (no cwd field, matched by encoded project dir).
        let encoded_b = encode_claude_project_dir(&repo_b_canon);
        let claude_b = home
            .join(".claude/projects")
            .join(&encoded_b)
            .join("claude-b.jsonl");
        std::fs::create_dir_all(claude_b.parent().unwrap()).unwrap();
        std::fs::write(
            &claude_b,
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Beta repo secret work\"}}\n",
        )
        .unwrap();

        // 5. Agy session with Command Working Directory metadata for repo_a_sub.
        let agy_file = home
            .join(".gemini/antigravity-cli/brain/agy-ws-1/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(agy_file.parent().unwrap()).unwrap();
        let agy_content = format!(
            "<USER_REQUEST>\nAudit FTS5 ranking\n</USER_REQUEST>\nCommand Working Directory: {}\n",
            repo_a_sub.display()
        );
        std::fs::write(
            &agy_file,
            format!(
                "{{\"type\":\"USER_INPUT\",\"content\":{}}}\n",
                serde_json::to_string(&agy_content).unwrap()
            ),
        )
        .unwrap();

        let sessions = discover_resumable_sessions_in(&state, "host", &home);

        let tab_a = sessions.iter().find(|s| s.id == "tab-a").unwrap();
        assert_eq!(
            tab_a.workspace.as_deref(),
            Some(repo_a_canon.to_string_lossy().as_ref())
        );
        assert_eq!(tab_a.verified_marks, 2);
        assert_eq!(
            tab_a.opening_prompt,
            "Fix the SQLite WAL checkpoint deadlock"
        );
        assert_eq!(tab_a.latest_prompt, "lgtm!");
        assert_eq!(
            tab_a.title, "Fix the SQLite WAL checkpoint deadlock",
            "short confirmation 'lgtm!' must not overwrite richer opening_prompt"
        );
        assert!(session_matches_workspace(tab_a, &repo_a));
        assert!(!session_matches_workspace(tab_a, &repo_b));
        // Replay remains verbatim and skips session_meta.
        let replay = extract_conversation_replay(&tab_a.path, SessionSource::MorpheusTab).unwrap();
        assert_eq!(replay.messages.len(), 3);
        assert!(replay.messages[0].text.contains("[MORPHEUS HANDOFF"));

        let legacy = sessions.iter().find(|s| s.id == legacy_fork).unwrap();
        assert!(session_matches_workspace(legacy, &repo_a));
        assert!(!session_matches_workspace(legacy, &repo_b));

        let codex = sessions.iter().find(|s| s.id == "codex-a").unwrap();
        assert!(session_matches_workspace(codex, &repo_a));
        assert!(!session_matches_workspace(codex, &repo_b));

        let claude = sessions.iter().find(|s| s.id == "claude-b").unwrap();
        assert!(session_matches_workspace(claude, &repo_b));
        assert!(!session_matches_workspace(claude, &repo_a));

        let agy = sessions.iter().find(|s| s.id == "agy-ws-1").unwrap();
        assert!(session_matches_workspace(agy, &repo_a));
        assert!(!session_matches_workspace(agy, &repo_b));

        // ParsedSessionQuery supports repo:, workspace:, and since:<dur>.
        let q_repo = ParsedSessionQuery::parse("repo:repo-alpha since:7d");
        assert_eq!(q_repo.project.as_deref(), Some("repo-alpha"));
        assert!(q_repo.after_unix_ms.is_some());
        assert!(q_repo.matches_filters(tab_a));
        assert!(!q_repo.matches_filters(claude));

        assert!(ParsedSessionQuery::parse("since:30m")
            .after_unix_ms
            .is_some());
        assert!(ParsedSessionQuery::parse("since:2w")
            .after_unix_ms
            .is_some());
        assert!(ParsedSessionQuery::parse("since:24h")
            .after_unix_ms
            .is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_since_unix_ms_is_utf8_safe_and_rejects_invalid_or_overflow() {
        let now_ms = 1_800_000_000_000u64;
        assert_eq!(parse_since_unix_ms("60s", now_ms), Some(now_ms - 60_000));
        assert_eq!(parse_since_unix_ms("30m", now_ms), Some(now_ms - 1_800_000));
        assert_eq!(
            parse_since_unix_ms("24h", now_ms),
            Some(now_ms - 86_400_000)
        );
        assert_eq!(
            parse_since_unix_ms("7d", now_ms),
            Some(now_ms - 7 * 86_400_000)
        );
        assert_eq!(
            parse_since_unix_ms("2w", now_ms),
            Some(now_ms - 14 * 86_400_000)
        );
        assert!(parse_since_unix_ms("2026-03-15", now_ms).is_some());
        assert!(parse_since_unix_ms("2024-02-29", now_ms).is_some());

        // Multi-byte UTF-8 suffixes must return None without ever panicking.
        assert_eq!(parse_since_unix_ms("7天", now_ms), None);
        assert_eq!(parse_since_unix_ms("é", now_ms), None);
        assert_eq!(parse_since_unix_ms("1🔥", now_ms), None);
        // Zero, overflow, and invalid calendar dates must return None.
        assert_eq!(parse_since_unix_ms("0d", now_ms), None);
        assert_eq!(parse_since_unix_ms("99999999999999999999w", now_ms), None);
        assert_eq!(parse_since_unix_ms("2025-02-29", now_ms), None);
        assert_eq!(parse_since_unix_ms("2026-13-01", now_ms), None);
        assert_eq!(parse_since_unix_ms("", now_ms), None);

        // ParsedSessionQuery must not panic on UTF-8 since: values.
        let parsed = ParsedSessionQuery::parse("since:7天 hello");
        assert!(parsed.after_unix_ms.is_none());
        assert_eq!(parsed.text.as_deref(), Some("since:7天 hello"));
    }

    #[test]
    fn workspace_matcher_enforces_git_boundary_and_qwen_project_slug() {
        let root = crate::test_support::temp_dir("ws-git-boundary");
        let non_git_parent = root.join("documents");
        let outer_repo = non_git_parent.join("outer-repo");
        let outer_sub = outer_repo.join("packages").join("app");
        let nested_repo = outer_repo.join("nested-repo");
        std::fs::create_dir_all(&outer_sub).unwrap();
        std::fs::create_dir_all(&nested_repo).unwrap();

        let init_git = |dir: &Path| {
            let status = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir)
                .status()
                .expect("git init");
            assert!(status.success());
        };
        init_git(&outer_repo);
        init_git(&nested_repo);

        let make_session =
            |ws: Option<&Path>, source: SessionSource, path: PathBuf| ResumableSession {
                is_child: false,
                id: "s1".into(),
                source,
                source_label: "s1".into(),
                title: "t".into(),
                excerpt: String::new(),
                path,
                updated_unix_ms: 1,
                turns: 1,
                lineage: None,
                workspace: ws.map(|p| p.display().to_string()),
                opening_prompt: String::new(),
                latest_prompt: String::new(),
                verified_marks: 0,
            };

        let outer_session = make_session(
            Some(&outer_repo),
            SessionSource::MorpheusTab,
            root.join("a"),
        );
        let outer_sub_session =
            make_session(Some(&outer_sub), SessionSource::MorpheusTab, root.join("b"));
        let nested_session = make_session(
            Some(&nested_repo),
            SessionSource::MorpheusTab,
            root.join("c"),
        );

        // Running from a non-git parent (like $HOME or ~/Documents) must NEVER leak nested repos.
        assert!(!session_matches_workspace(&outer_session, &non_git_parent));
        assert!(!session_matches_workspace(&nested_session, &non_git_parent));
        let non_git_matcher = WorkspaceMatcher::new(&non_git_parent);
        assert!(!non_git_matcher.matches(&outer_session));
        assert!(!non_git_matcher.matches(&nested_session));

        // Outer repo matches its own non-repo subdirectory, but NEVER leaks nested independent git repo.
        assert!(session_matches_workspace(&outer_sub_session, &outer_repo));
        assert!(!session_matches_workspace(&nested_session, &outer_repo));

        let outer_matcher = WorkspaceMatcher::new(&outer_repo);
        assert!(outer_matcher.matches(&outer_session));
        assert!(outer_matcher.matches(&outer_sub_session));
        assert!(!outer_matcher.matches(&nested_session));
        // Repeated check hits the cache and returns the same boundary decision.
        assert!(!outer_matcher.matches(&nested_session));

        // Nested repo deep subdirectory also stays isolated from outer repo.
        let nested_sub = nested_repo.join("deep/sub");
        std::fs::create_dir_all(&nested_sub).unwrap();
        let nested_sub_session = make_session(
            Some(&nested_sub),
            SessionSource::MorpheusTab,
            root.join("c2"),
        );
        assert!(!outer_matcher.matches(&nested_sub_session));
        assert!(!session_matches_workspace(&nested_sub_session, &outer_repo));

        // Deleted subdirectory session `outer_repo/old_subdir` still matches `outer_repo`.
        let deleted_sub = outer_repo.join("old_subdir");
        let deleted_sub_session = make_session(
            Some(&deleted_sub),
            SessionSource::MorpheusTab,
            root.join("d"),
        );
        assert!(outer_matcher.matches(&deleted_sub_session));
        assert!(session_matches_workspace(&deleted_sub_session, &outer_repo));

        // Sibling / unrelated repo matches false (zero git subprocesses).
        let sibling_repo = non_git_parent.join("sibling-repo");
        std::fs::create_dir_all(&sibling_repo).unwrap();
        init_git(&sibling_repo);
        let sibling_session = make_session(
            Some(&sibling_repo),
            SessionSource::MorpheusTab,
            root.join("e"),
        );
        assert!(!outer_matcher.matches(&sibling_session));
        assert!(!session_matches_workspace(&sibling_session, &outer_repo));

        // Qwen session without explicit workspace matches via encoded project dir slug.
        let outer_canon = canonical_workspace_path(&outer_repo);
        let qwen_slug = encode_claude_project_dir(&outer_canon);
        let qwen_path = root
            .join(".qwen")
            .join("projects")
            .join(qwen_slug)
            .join("chats")
            .join("qwen-1.jsonl");
        let qwen_session = make_session(None, SessionSource::Qwen, qwen_path);
        assert!(session_matches_workspace(&qwen_session, &outer_repo));
        assert!(outer_matcher.matches(&qwen_session));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn qwen_harness_filter_alias_and_fork_preserves_session_meta_at_line_one() {
        assert!(SessionSource::Qwen.matches_harness_filter("qwen"));
        assert!(SessionSource::Qwen.matches_harness_filter("qwen-code"));
        assert!(SessionSource::Qwen.matches_harness_filter("QWEN"));
        assert!(!SessionSource::Qwen.matches_harness_filter("claude"));

        let root = crate::test_support::temp_dir("qwen-and-fork-meta");
        let state = root.join("state");
        let home = root.join("home");
        let repo = root.join("my-repo");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        // Seed a large (>70KB) transcript with workspace: session_meta MUST be on line 1.
        let big_body = "x".repeat(70 * 1024);
        let msgs = vec![PreviewMessage {
            role: PreviewRole::User,
            label: None,
            acp_session_id: None,
            text: big_body,
            tools: Vec::new(),
            model: None,
            footer: None,
            thought: None,
        }];
        assert!(seed_morpheus_transcript_with_workspace(
            &state,
            "host",
            "seeded-tab",
            &msgs,
            Some(&repo)
        )
        .unwrap());
        let seeded_raw =
            std::fs::read_to_string(morpheus_transcript_path(&state, "host", "seeded-tab"))
                .unwrap();
        let first_line = seeded_raw.lines().next().unwrap_or("");
        assert!(
            first_line.contains("\"kind\":\"session_meta\""),
            "session_meta must be line 1 before messages, got: {first_line}"
        );

        // Forking preserves session_meta on line 1 while stripping session_lineage.
        assert!(
            copy_morpheus_transcript_for_fork(&state, "host", "seeded-tab", "forked-tab").unwrap()
        );
        let forked_raw =
            std::fs::read_to_string(morpheus_transcript_path(&state, "host", "forked-tab"))
                .unwrap();
        let fork_first = forked_raw.lines().next().unwrap_or("");
        assert!(
            fork_first.contains("\"kind\":\"session_meta\""),
            "forked transcript must preserve session_meta on line 1, got: {fork_first}"
        );
        let discovered = discover_resumable_sessions_in(&state, "host", &home);
        let fork_sess = discovered
            .iter()
            .find(|s| s.id == "forked-tab")
            .expect("forked tab discovered");
        assert!(session_matches_workspace(fork_sess, &repo));

        let _ = std::fs::remove_dir_all(&root);
    }
}
