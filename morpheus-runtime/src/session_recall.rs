//! Disposable SQLite FTS5 session recall engine.
//!
//! Indexes Morpheus and foreign harness sessions incrementally into
//! `<state_dir>/.morpheus/sessions_fts.sqlite` without ever mutating foreign
//! session files. The database is purely derived and self-heals on corruption
//! or schema mismatch.
//!
//! Strict repo privacy boundary: by default (`RecallScope::CurrentRepo`),
//! sessions from unrelated repositories are never returned unless the caller
//! explicitly opts into `RecallScope::AllRepos` / `allow_all_repos = true`.

use crate::diagnostics::redact_secrets_preserving_paths;
use crate::error::{Result, RuntimeError};
use crate::hooks::Regex;
use crate::sessions::{
    discover_resumable_sessions_streaming_with_home, extract_conversation_replay,
    session_matches_workspace, strip_morpheus_wrappers, PreviewMessage, PreviewRole,
    ResumableSession, SessionSource, WorkspaceMatcher,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SESSION_RECALL_SCHEMA_VERSION: i64 = 1;
const DEFAULT_RECALL_LIMIT: usize = 8;
const MAX_RECALL_LIMIT: usize = 50;
const DEFAULT_SKETCH_MAX_CHARS: usize = 4_000;
const DEFAULT_TURNS_MAX_CHARS: usize = 12_000;

/// Scope controlling the repository privacy boundary for session recall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecallScope {
    /// Strict boundary: only sessions attributed to this repository/workspace.
    CurrentRepo(PathBuf),
    /// Explicitly opt into cross-repository search.
    AllRepos,
}

/// Options for [`recall_sessions`].
#[derive(Debug, Clone)]
pub struct RecallOptions {
    pub query: String,
    pub scope: RecallScope,
    pub harness: Option<String>,
    pub since_unix_ms: Option<u64>,
    pub include_children: bool,
    pub limit: usize,
}

impl RecallOptions {
    pub fn for_repo(query: impl Into<String>, workspace: impl Into<PathBuf>) -> Self {
        Self {
            query: query.into(),
            scope: RecallScope::CurrentRepo(workspace.into()),
            harness: None,
            since_unix_ms: None,
            include_children: false,
            limit: DEFAULT_RECALL_LIMIT,
        }
    }
}

/// One 1-based user+assistant exchange inside a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExchange {
    pub turn_index: usize,
    pub user_text: String,
    pub assistant_text: String,
    pub tools_summary: String,
    pub thought_text: String,
    pub has_error: bool,
}

/// One ranked, exchange-framed recall hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallHit {
    pub session_id: String,
    pub source: SessionSource,
    pub full_label: String,
    pub path: PathBuf,
    pub workspace: Option<String>,
    pub title: String,
    pub updated_unix_ms: u64,
    pub opening_ask: String,
    pub matched_snippet: String,
    pub assistant_conclusion: String,
    pub tools_used: String,
    pub turn_index: usize,
    pub total_exchanges: usize,
    pub verified_marks: u32,
    pub has_error: bool,
    pub score: f64,
    pub uri: String,
}

/// Response from [`recall_sessions`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallResponse {
    pub query: String,
    pub scope_all_repos: bool,
    pub indexed_sessions: usize,
    pub total_matches: usize,
    pub hits: Vec<RecallHit>,
}

impl RecallResponse {
    /// Compact one-line-per-hit formatter for low-token scanning.
    pub fn format_oneline(&self) -> String {
        if self.hits.is_empty() {
            return format!("No matching sessions for {:?}.", self.query);
        }
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Recall ({} hit(s), {} indexed, scope={}):",
            self.hits.len(),
            self.indexed_sessions,
            if self.scope_all_repos { "all" } else { "repo" }
        );
        for hit in &self.hits {
            let mark_badge = if hit.verified_marks > 0 {
                format!(" [marks:{}]", hit.verified_marks)
            } else {
                String::new()
            };
            let err_badge = if hit.has_error { " [err]" } else { "" };
            let snippet = collapse_oneline(&hit.matched_snippet, 120);
            let _ = writeln!(
                out,
                "- {} (turn {}/{}){}{} | {} | {}",
                hit.uri,
                hit.turn_index,
                hit.total_exchanges,
                mark_badge,
                err_badge,
                collapse_oneline(&hit.title, 72),
                snippet
            );
        }
        out.trim_end().to_string()
    }

    /// Detailed exchange-framed formatter with opening ask, matched snippet,
    /// assistant conclusion, tools, and progressive disclosure URIs.
    pub fn format_full(&self) -> String {
        if self.hits.is_empty() {
            return format!("No matching sessions for {:?}.", self.query);
        }
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Session recall for {:?} ({} hit(s), {} indexed, scope={}):",
            self.query,
            self.hits.len(),
            self.indexed_sessions,
            if self.scope_all_repos { "all" } else { "repo" }
        );
        for (idx, hit) in self.hits.iter().enumerate() {
            let mark_badge = if hit.verified_marks > 0 {
                format!(" verified_marks={}", hit.verified_marks)
            } else {
                String::new()
            };
            let err_badge = if hit.has_error { " has_error=true" } else { "" };
            let _ = writeln!(
                out,
                "\n[{}] {} (turn {}/{}{}{} score={:.2})",
                idx + 1,
                hit.full_label,
                hit.turn_index,
                hit.total_exchanges,
                mark_badge,
                err_badge,
                hit.score
            );
            let _ = writeln!(out, "  uri: {}", hit.uri);
            if let Some(ws) = hit.workspace.as_deref() {
                let _ = writeln!(out, "  workspace: {ws}");
            }
            if !hit.opening_ask.is_empty() {
                let _ = writeln!(
                    out,
                    "  opening: {}",
                    collapse_oneline(&hit.opening_ask, 180)
                );
            }
            if !hit.matched_snippet.is_empty() {
                let _ = writeln!(
                    out,
                    "  match: {}",
                    collapse_oneline(&hit.matched_snippet, 260)
                );
            }
            if !hit.assistant_conclusion.is_empty() {
                let _ = writeln!(
                    out,
                    "  conclusion: {}",
                    collapse_oneline(&hit.assistant_conclusion, 220)
                );
            }
            if !hit.tools_used.is_empty() {
                let _ = writeln!(out, "  tools: {}", collapse_oneline(&hit.tools_used, 160));
            }
        }
        out.trim_end().to_string()
    }
}

/// Summary row returned by [`list_sessions_summary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub source: SessionSource,
    pub full_label: String,
    pub path: PathBuf,
    pub workspace: Option<String>,
    pub title: String,
    pub opening_prompt: String,
    pub latest_prompt: String,
    pub updated_unix_ms: u64,
    pub turns: usize,
    pub verified_marks: u32,
    pub is_child: bool,
    pub uri: String,
}

/// Format a list of [`SessionSummary`] rows for agent/tool consumption.
pub fn format_sessions_summary(summaries: &[SessionSummary], scope_all_repos: bool) -> String {
    if summaries.is_empty() {
        return format!(
            "No sessions found (scope={}).",
            if scope_all_repos { "all" } else { "repo" }
        );
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Sessions ({} shown, scope={}):",
        summaries.len(),
        if scope_all_repos { "all" } else { "repo" }
    );
    for s in summaries {
        let marks = if s.verified_marks > 0 {
            format!(" [marks:{}]", s.verified_marks)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "- {} ({} turns){} | {} | uri: {}",
            s.full_label,
            s.turns,
            marks,
            collapse_oneline(&s.title, 110),
            s.uri
        );
    }
    out.trim_end().to_string()
}

/// One milestone in a [`SessionSketch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SketchMilestone {
    pub turn_index: usize,
    pub user_summary: String,
    pub assistant_summary: String,
    pub tools_used: String,
    pub has_error: bool,
}

/// Deterministic timeline sketch of a single session under a character budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSketch {
    pub session_id: String,
    pub full_label: String,
    pub workspace: Option<String>,
    pub title: String,
    pub updated_unix_ms: u64,
    pub total_exchanges: usize,
    pub verified_marks: u32,
    pub milestones: Vec<SketchMilestone>,
    pub truncated: bool,
}

impl SessionSketch {
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Session sketch: {} ({} exchanges, verified_marks={})",
            self.full_label, self.total_exchanges, self.verified_marks
        );
        if let Some(ws) = self.workspace.as_deref() {
            let _ = writeln!(out, "workspace: {ws}");
        }
        let _ = writeln!(out, "title: {}", self.title);
        for m in &self.milestones {
            let err = if m.has_error { " [err]" } else { "" };
            let _ = writeln!(out, "\n[turn {}]{err}", m.turn_index);
            if !m.user_summary.is_empty() {
                let _ = writeln!(out, "  user: {}", m.user_summary);
            }
            if !m.tools_used.is_empty() {
                let _ = writeln!(out, "  tools: {}", m.tools_used);
            }
            if !m.assistant_summary.is_empty() {
                let _ = writeln!(out, "  assistant: {}", m.assistant_summary);
            }
        }
        if self.truncated {
            let _ = writeln!(
                out,
                "\n... truncated to budget; read specific turns with session://{}/turns/<from>-<to>",
                self.session_id
            );
        }
        out.trim_end().to_string()
    }
}

/// One match inside [`SessionScanResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionScanMatch {
    pub turn_index: usize,
    pub role: String,
    pub snippet: String,
    pub has_error: bool,
    pub uri: String,
}

/// Literal or regex scan result inside a single session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionScanResult {
    pub session_id: String,
    pub full_label: String,
    pub query: String,
    pub is_regex: bool,
    pub total_exchanges: usize,
    pub total_matches: usize,
    pub matches: Vec<SessionScanMatch>,
}

impl SessionScanResult {
    pub fn format_text(&self) -> String {
        if self.matches.is_empty() {
            return format!(
                "No matches for {:?} in {} ({} exchanges).",
                self.query, self.full_label, self.total_exchanges
            );
        }
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Scan {} for {:?} ({} shown / {} total matches, {} exchanges):",
            self.full_label,
            self.query,
            self.matches.len(),
            self.total_matches,
            self.total_exchanges
        );
        for m in &self.matches {
            let err = if m.has_error { " [err]" } else { "" };
            let _ = writeln!(
                out,
                "- turn {} ({}){err} | {} | {}",
                m.turn_index, m.role, m.uri, m.snippet
            );
        }
        out.trim_end().to_string()
    }
}

/// Bounded 1-based inclusive window of exchanges from a single session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurnsView {
    pub session_id: String,
    pub full_label: String,
    pub workspace: Option<String>,
    pub from_turn: usize,
    pub to_turn: usize,
    pub total_exchanges: usize,
    pub verified_marks: u32,
    pub exchanges: Vec<SessionExchange>,
    pub truncated: bool,
}

impl SessionTurnsView {
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Session turns: {} (turns {}-{} of {}, verified_marks={})",
            self.full_label,
            self.from_turn,
            self.to_turn,
            self.total_exchanges,
            self.verified_marks
        );
        for ex in &self.exchanges {
            let err = if ex.has_error { " [err]" } else { "" };
            let _ = writeln!(out, "\n=== Turn {}{err} ===", ex.turn_index);
            if !ex.user_text.is_empty() {
                let _ = writeln!(out, "User:\n{}", ex.user_text);
            }
            if !ex.thought_text.is_empty() {
                let _ = writeln!(out, "Thought:\n{}", ex.thought_text);
            }
            if !ex.tools_summary.is_empty() {
                let _ = writeln!(out, "Tools:\n{}", ex.tools_summary);
            }
            if !ex.assistant_text.is_empty() {
                let _ = writeln!(out, "Assistant:\n{}", ex.assistant_text);
            }
        }
        if self.truncated {
            let _ = writeln!(out, "\n... output truncated to max_chars budget.");
        }
        out.trim_end().to_string()
    }
}

/// Disposable SQLite FTS5 index path under `<state_dir>/.morpheus/sessions_fts.sqlite`.
pub fn sessions_fts_index_path(state_dir: &Path) -> PathBuf {
    state_dir.join(".morpheus").join("sessions_fts.sqlite")
}

fn sql_err(err: rusqlite::Error) -> RuntimeError {
    RuntimeError::Memory(format!("session_recall sqlite: {err}"))
}

fn remove_sqlite_files(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", db_path.display()));
        let _ = std::fs::remove_file(sidecar);
    }
}

const REBUILD_LOCK_STALE_SECS: u64 = 60;
const REBUILD_LOCK_MAX_ATTEMPTS: usize = 40;

enum OpenOutcome {
    Ready(Connection),
    NeedsInit,
    NeedsRebuild,
    Error(RuntimeError),
}

struct RebuildLockGuard(PathBuf);

impl Drop for RebuildLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn is_sqlite_corruption(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
            )
    )
}

fn is_sqlite_busy_or_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn classify_open_error(err: rusqlite::Error) -> OpenOutcome {
    if is_sqlite_corruption(&err) {
        OpenOutcome::NeedsRebuild
    } else {
        OpenOutcome::Error(sql_err(err))
    }
}

fn acquire_rebuild_lock(db_path: &Path) -> Result<RebuildLockGuard> {
    let lock_path = PathBuf::from(format!("{}.lock", db_path.display()));
    for _ in 0..REBUILD_LOCK_MAX_ATTEMPTS {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => return Ok(RebuildLockGuard(lock_path)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let is_stale = std::fs::metadata(&lock_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                    .is_some_and(|age| age >= Duration::from_secs(REBUILD_LOCK_STALE_SECS));
                if is_stale {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(RuntimeError::Io(err)),
        }
    }
    Err(RuntimeError::Memory(format!(
        "session_recall sqlite rebuild lock busy: {}",
        lock_path.display()
    )))
}

fn ensure_wal_mode(conn: &Connection) -> rusqlite::Result<()> {
    const MAX_ATTEMPTS: usize = 16;
    let deadline = Instant::now() + Duration::from_secs(3);
    for attempt in 0..MAX_ATTEMPTS {
        let mode: String = match conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)) {
            Ok(m) => m,
            Err(err)
                if is_sqlite_busy_or_locked(&err)
                    && attempt + 1 < MAX_ATTEMPTS
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10 + (attempt as u64) * 10));
                continue;
            }
            Err(err) => return Err(err),
        };
        if mode.eq_ignore_ascii_case("wal") {
            return conn.execute_batch("PRAGMA synchronous = NORMAL;");
        }
        match conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;") {
            Ok(()) => return Ok(()),
            Err(err)
                if is_sqlite_busy_or_locked(&err)
                    && attempt + 1 < MAX_ATTEMPTS
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10 + (attempt as u64) * 10));
            }
            Err(err) => return Err(err),
        }
    }
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
}

fn init_schema_in_place(conn: &Connection, enable_wal: bool) -> rusqlite::Result<()> {
    if enable_wal {
        ensure_wal_mode(conn)?;
    }
    let ddl = format!(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS sessions_meta (
             session_path TEXT PRIMARY KEY,
             search_path TEXT NOT NULL,
             session_id TEXT NOT NULL,
             source TEXT NOT NULL,
             source_label TEXT NOT NULL,
             title TEXT NOT NULL,
             opening_prompt TEXT NOT NULL,
             latest_prompt TEXT NOT NULL,
             workspace TEXT,
             is_child INTEGER NOT NULL,
             updated_unix_ms INTEGER NOT NULL,
             verified_marks INTEGER NOT NULL,
             mtime_ms INTEGER NOT NULL,
             size_bytes INTEGER NOT NULL,
             total_exchanges INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS session_exchanges (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             session_path TEXT NOT NULL,
             turn_index INTEGER NOT NULL,
             user_text TEXT NOT NULL,
             assistant_text TEXT NOT NULL,
             tools_summary TEXT NOT NULL,
             thought_text TEXT NOT NULL,
             has_error INTEGER NOT NULL,
             UNIQUE(session_path, turn_index)
         );
         CREATE INDEX IF NOT EXISTS idx_session_exchanges_path ON session_exchanges(session_path);
         CREATE VIRTUAL TABLE IF NOT EXISTS exchanges_fts USING fts5(
             session_path UNINDEXED,
             turn_index UNINDEXED,
             title,
             user_text,
             assistant_text,
             tools_summary,
             tokenize='porter unicode61'
         );
         PRAGMA user_version = {SESSION_RECALL_SCHEMA_VERSION};
         COMMIT;"
    );
    if let Err(err) = conn.execute_batch(&ddl) {
        let _ = conn.execute_batch("ROLLBACK;");
        return Err(err);
    }
    Ok(())
}

fn open_in_memory_index() -> Result<Connection> {
    let conn = Connection::open_in_memory().map_err(sql_err)?;
    init_schema_in_place(&conn, false).map_err(sql_err)?;
    Ok(conn)
}

fn open_or_init_index(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match try_open_and_verify_schema(db_path) {
        OpenOutcome::Ready(conn) => Ok(conn),
        OpenOutcome::Error(err) => Err(err),
        OpenOutcome::NeedsInit => {
            let _guard = acquire_rebuild_lock(db_path)?;
            match try_open_and_verify_schema(db_path) {
                OpenOutcome::Ready(conn) => Ok(conn),
                OpenOutcome::Error(err) => Err(err),
                OpenOutcome::NeedsInit => {
                    let conn = Connection::open(db_path).map_err(sql_err)?;
                    conn.busy_timeout(Duration::from_secs(3)).map_err(sql_err)?;
                    init_schema_in_place(&conn, true).map_err(sql_err)?;
                    Ok(conn)
                }
                OpenOutcome::NeedsRebuild => {
                    remove_sqlite_files(db_path);
                    let conn = Connection::open(db_path).map_err(sql_err)?;
                    conn.busy_timeout(Duration::from_secs(3)).map_err(sql_err)?;
                    init_schema_in_place(&conn, true).map_err(sql_err)?;
                    Ok(conn)
                }
            }
        }
        OpenOutcome::NeedsRebuild => {
            let _guard = acquire_rebuild_lock(db_path)?;
            match try_open_and_verify_schema(db_path) {
                OpenOutcome::Ready(conn) => Ok(conn),
                OpenOutcome::Error(err) => Err(err),
                OpenOutcome::NeedsInit => {
                    let conn = Connection::open(db_path).map_err(sql_err)?;
                    conn.busy_timeout(Duration::from_secs(3)).map_err(sql_err)?;
                    init_schema_in_place(&conn, true).map_err(sql_err)?;
                    Ok(conn)
                }
                OpenOutcome::NeedsRebuild => {
                    remove_sqlite_files(db_path);
                    let conn = Connection::open(db_path).map_err(sql_err)?;
                    conn.busy_timeout(Duration::from_secs(3)).map_err(sql_err)?;
                    init_schema_in_place(&conn, true).map_err(sql_err)?;
                    Ok(conn)
                }
            }
        }
    }
}

fn try_open_and_verify_schema(db_path: &Path) -> OpenOutcome {
    let conn = match Connection::open(db_path) {
        Ok(c) => c,
        Err(err) => return classify_open_error(err),
    };
    if let Err(err) = conn.busy_timeout(Duration::from_secs(3)) {
        return classify_open_error(err);
    }
    let version: i64 = match conn.query_row("PRAGMA user_version", [], |r| r.get(0)) {
        Ok(v) => v,
        Err(err) => return classify_open_error(err),
    };
    if version == 0 {
        return OpenOutcome::NeedsInit;
    }
    if let Err(err) = ensure_wal_mode(&conn) {
        return classify_open_error(err);
    }
    if version != SESSION_RECALL_SCHEMA_VERSION {
        return OpenOutcome::NeedsRebuild;
    }
    // Verify required tables exist and are readable.
    let table_count: i64 = match conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE name IN ('sessions_meta', 'session_exchanges', 'exchanges_fts')",
        [],
        |r| r.get(0),
    ) {
        Ok(c) => c,
        Err(err) => return classify_open_error(err),
    };
    if table_count != 3 {
        return OpenOutcome::NeedsRebuild;
    }
    // Lightweight integrity probe on both sessions_meta and exchanges_fts.
    if let Err(err) = conn.query_row("SELECT COUNT(*) FROM sessions_meta", [], |r| {
        r.get::<_, i64>(0)
    }) {
        return classify_open_error(err);
    }
    if let Err(err) = conn
        .query_row("SELECT rowid FROM exchanges_fts LIMIT 1", [], |r| {
            r.get::<_, i64>(0)
        })
        .optional()
    {
        if is_sqlite_busy_or_locked(&err) {
            return OpenOutcome::Error(sql_err(err));
        }
        if is_sqlite_corruption(&err)
            || err.to_string().contains("exchanges_fts")
            || err.to_string().contains("malformed")
        {
            return OpenOutcome::NeedsRebuild;
        }
        return OpenOutcome::Error(sql_err(err));
    }
    OpenOutcome::Ready(conn)
}

fn file_fingerprint(path: &Path) -> (i64, i64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let size_bytes = meta.len() as i64;
    (mtime_ms, size_bytes)
}

fn discover_all_sessions(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
) -> Vec<ResumableSession> {
    let mut sessions = Vec::new();
    match home_override {
        Some(home) => {
            discover_resumable_sessions_streaming_with_home(state_dir, host, Some(home), |s| {
                sessions.push(s);
                true
            });
        }
        None => {
            crate::sessions::discover_resumable_sessions_streaming(state_dir, host, |s| {
                sessions.push(s);
                true
            });
        }
    }
    sessions
}

/// Group flat `PreviewMessage` replay turns into 1-based `SessionExchange`s.
pub(crate) fn group_messages_into_exchanges(messages: &[PreviewMessage]) -> Vec<SessionExchange> {
    let mut exchanges: Vec<SessionExchange> = Vec::new();
    for msg in messages {
        match msg.role {
            PreviewRole::User => {
                let turn_index = exchanges.len() + 1;
                exchanges.push(SessionExchange {
                    turn_index,
                    user_text: redact_secrets_preserving_paths(msg.text.trim()),
                    assistant_text: String::new(),
                    tools_summary: String::new(),
                    thought_text: String::new(),
                    has_error: false,
                });
            }
            PreviewRole::Assistant => {
                if exchanges.is_empty() {
                    exchanges.push(SessionExchange {
                        turn_index: 1,
                        user_text: String::new(),
                        assistant_text: String::new(),
                        tools_summary: String::new(),
                        thought_text: String::new(),
                        has_error: false,
                    });
                }
                let Some(ex) = exchanges.last_mut() else {
                    continue;
                };
                let text = redact_secrets_preserving_paths(msg.text.trim());
                if !text.is_empty() {
                    if !ex.assistant_text.is_empty() {
                        ex.assistant_text.push_str("\n\n");
                    }
                    ex.assistant_text.push_str(&text);
                }
                if let Some(thought) = msg
                    .thought
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    let clean_thought = redact_secrets_preserving_paths(thought);
                    if !ex.thought_text.is_empty() {
                        ex.thought_text.push_str("\n\n");
                    }
                    ex.thought_text.push_str(&clean_thought);
                }
                for tool in &msg.tools {
                    if tool.is_error {
                        ex.has_error = true;
                    }
                    let summary = redact_secrets_preserving_paths(tool.summary.trim());
                    let entry = if summary.is_empty() {
                        if tool.is_error {
                            format!("{} [ERR]", tool.tool)
                        } else {
                            tool.tool.clone()
                        }
                    } else if tool.is_error {
                        format!("{}({}) [ERR]", tool.tool, summary)
                    } else {
                        format!("{}({})", tool.tool, summary)
                    };
                    if !ex.tools_summary.is_empty() {
                        ex.tools_summary.push_str("; ");
                    }
                    ex.tools_summary.push_str(&entry);
                }
            }
        }
    }
    exchanges
}

fn load_session_exchanges(session: &ResumableSession) -> Vec<SessionExchange> {
    let mut exchanges = match extract_conversation_replay(&session.path, session.source.clone()) {
        Ok(replay) => group_messages_into_exchanges(&replay.messages),
        Err(_) => Vec::new(),
    };
    if exchanges.is_empty() && !session.title.trim().is_empty() {
        exchanges.push(SessionExchange {
            turn_index: 1,
            user_text: redact_secrets_preserving_paths(&session.title),
            assistant_text: String::new(),
            tools_summary: String::new(),
            thought_text: String::new(),
            has_error: false,
        });
    }
    exchanges
}

struct SyncReport {
    indexed_sessions: usize,
    sessions_by_path: HashMap<String, ResumableSession>,
}

/// Incrementally sync discovered sessions into the disposable SQLite FTS5 DB.
/// Unchanged files (same `path`, `mtime_ms`, `size_bytes`) perform zero JSON
/// replay parsing; removed files are pruned; new/modified files are upserted
/// in one transaction.
fn sync_index(conn: &mut Connection, sessions: Vec<ResumableSession>) -> Result<SyncReport> {
    let mut existing: HashMap<String, (i64, i64, u32, String)> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT session_path, mtime_ms, size_bytes, verified_marks, title
                 FROM sessions_meta",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, u32>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(sql_err)?;
        for row in rows.flatten() {
            existing.insert(row.0, (row.1, row.2, row.3, row.4));
        }
    }

    let mut current_paths: HashSet<String> = HashSet::with_capacity(sessions.len());
    let mut sessions_by_path: HashMap<String, ResumableSession> =
        HashMap::with_capacity(sessions.len());
    let mut to_upsert: Vec<(
        String,
        String,
        ResumableSession,
        i64,
        i64,
        Vec<SessionExchange>,
    )> = Vec::new();
    let mut meta_updates: Vec<(String, u32, u64, String, Option<String>)> = Vec::new();

    for session in sessions {
        let key = session.path.to_string_lossy().into_owned();
        let search_path = session.search_path();
        let search_path_str = search_path.to_string_lossy().into_owned();
        let (mtime_ms, size_bytes) = file_fingerprint(&search_path);
        current_paths.insert(key.clone());

        let unchanged = existing
            .get(&key)
            .is_some_and(|(old_m, old_s, _, _)| *old_m == mtime_ms && *old_s == size_bytes);
        if unchanged {
            if let Some((_, _, old_marks, old_title)) = existing.get(&key) {
                if *old_marks != session.verified_marks || *old_title != session.title {
                    meta_updates.push((
                        key.clone(),
                        session.verified_marks,
                        session.updated_unix_ms,
                        redact_secrets_preserving_paths(&session.title),
                        session.workspace.clone(),
                    ));
                }
            }
        } else {
            let exchanges = load_session_exchanges(&session);
            to_upsert.push((
                key.clone(),
                search_path_str,
                session.clone(),
                mtime_ms,
                size_bytes,
                exchanges,
            ));
        }
        sessions_by_path.insert(key, session);
    }

    let removed: Vec<String> = existing
        .keys()
        .filter(|path| !current_paths.contains(*path))
        .cloned()
        .collect();

    if !removed.is_empty() || !to_upsert.is_empty() || !meta_updates.is_empty() {
        let tx = conn.transaction().map_err(sql_err)?;
        {
            let mut del_meta = tx
                .prepare("DELETE FROM sessions_meta WHERE session_path = ?1")
                .map_err(sql_err)?;
            let mut del_ex = tx
                .prepare("DELETE FROM session_exchanges WHERE session_path = ?1")
                .map_err(sql_err)?;
            let mut del_fts = tx
                .prepare("DELETE FROM exchanges_fts WHERE session_path = ?1")
                .map_err(sql_err)?;
            for path in &removed {
                del_meta.execute(params![path]).map_err(sql_err)?;
                del_ex.execute(params![path]).map_err(sql_err)?;
                del_fts.execute(params![path]).map_err(sql_err)?;
            }

            let mut upd_meta = tx
                .prepare(
                    "UPDATE sessions_meta
                     SET verified_marks = ?2, updated_unix_ms = ?3, title = ?4, workspace = ?5
                     WHERE session_path = ?1",
                )
                .map_err(sql_err)?;
            for (path, marks, updated, title, ws) in &meta_updates {
                upd_meta
                    .execute(params![path, marks, *updated as i64, title, ws])
                    .map_err(sql_err)?;
            }

            let mut ins_meta = tx
                .prepare(
                    "INSERT OR REPLACE INTO sessions_meta (
                        session_path, search_path, session_id, source, source_label,
                        title, opening_prompt, latest_prompt, workspace, is_child,
                        updated_unix_ms, verified_marks, mtime_ms, size_bytes, total_exchanges
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                )
                .map_err(sql_err)?;
            let mut ins_ex = tx
                .prepare(
                    "INSERT INTO session_exchanges (
                        session_path, turn_index, user_text, assistant_text,
                        tools_summary, thought_text, has_error
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(sql_err)?;
            let mut ins_fts = tx
                .prepare(
                    "INSERT INTO exchanges_fts (
                        session_path, turn_index, title, user_text, assistant_text, tools_summary
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(sql_err)?;

            for (key, search_path_str, session, mtime_ms, size_bytes, exchanges) in &to_upsert {
                del_ex.execute(params![key]).map_err(sql_err)?;
                del_fts.execute(params![key]).map_err(sql_err)?;
                let clean_title = redact_secrets_preserving_paths(&session.title);
                let clean_opening = redact_secrets_preserving_paths(&session.opening_prompt);
                let clean_latest = redact_secrets_preserving_paths(&session.latest_prompt);
                ins_meta
                    .execute(params![
                        key,
                        search_path_str,
                        session.id,
                        session.source.prefix(),
                        session.source_label,
                        clean_title,
                        clean_opening,
                        clean_latest,
                        session.workspace,
                        i64::from(session.is_child),
                        session.updated_unix_ms as i64,
                        session.verified_marks,
                        mtime_ms,
                        size_bytes,
                        exchanges.len() as i64,
                    ])
                    .map_err(sql_err)?;
                for ex in exchanges {
                    ins_ex
                        .execute(params![
                            key,
                            ex.turn_index as i64,
                            ex.user_text,
                            ex.assistant_text,
                            ex.tools_summary,
                            ex.thought_text,
                            i64::from(ex.has_error),
                        ])
                        .map_err(sql_err)?;
                    ins_fts
                        .execute(params![
                            key,
                            ex.turn_index as i64,
                            clean_title,
                            ex.user_text,
                            ex.assistant_text,
                            ex.tools_summary,
                        ])
                        .map_err(sql_err)?;
                }
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    Ok(SyncReport {
        indexed_sessions: sessions_by_path.len(),
        sessions_by_path,
    })
}

fn is_recall_stopword(token: &str) -> bool {
    matches!(
        token,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "can"
            | "did"
            | "do"
            | "does"
            | "for"
            | "from"
            | "had"
            | "has"
            | "have"
            | "how"
            | "i"
            | "in"
            | "is"
            | "it"
            | "its"
            | "me"
            | "my"
            | "of"
            | "on"
            | "or"
            | "our"
            | "should"
            | "that"
            | "the"
            | "their"
            | "them"
            | "there"
            | "these"
            | "they"
            | "this"
            | "to"
            | "was"
            | "we"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "why"
            | "will"
            | "with"
            | "would"
            | "you"
            | "your"
    )
}

fn extract_fts_content_tokens(query: &str) -> Vec<String> {
    let raw: Vec<String> = query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .collect();
    let filtered: Vec<String> = raw
        .iter()
        .filter(|t| !is_recall_stopword(t))
        .cloned()
        .collect();
    let mut out = if filtered.is_empty() { raw } else { filtered };
    let mut seen = HashSet::new();
    out.retain(|t| seen.insert(t.clone()));
    out
}

fn fts_quote_tokens(tokens: &[String], sep: &str) -> String {
    tokens
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(sep)
}

fn session_allowed_by_scope(session: &ResumableSession, scope: &RecallScope) -> bool {
    match scope {
        RecallScope::CurrentRepo(ws) => session_matches_workspace(session, ws),
        RecallScope::AllRepos => true,
    }
}

fn compute_ranked_score(
    bm25_raw: f64,
    updated_unix_ms: u64,
    verified_marks: u32,
    now_ms: u64,
) -> f64 {
    let rel = (-bm25_raw).max(0.05);
    let age_days = now_ms.saturating_sub(updated_unix_ms) as f64 / 86_400_000.0;
    let recency = 0.5 + 0.5 / (1.0 + age_days / 14.0);
    let mark_boost = if verified_marks > 0 {
        1.0 + 0.35 * (verified_marks.min(5) as f64).ln_1p()
    } else {
        1.0
    };
    rel * recency * mark_boost
}

fn build_turn_uri(session_id: &str, turn_index: usize, total_exchanges: usize) -> String {
    let from = turn_index.saturating_sub(1).max(1);
    let to = (turn_index + 1).min(total_exchanges.max(1));
    format!("session://{session_id}/turns/{from}-{to}")
}

/// Recall past sessions using BM25 FTS5 with recency decay and Verified-Mark
/// ranking boost, enforcing [`RecallScope::CurrentRepo`] by default.
pub fn recall_sessions(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    options: &RecallOptions,
) -> Result<RecallResponse> {
    let sessions = discover_all_sessions(state_dir, host, home_override);
    let db_path = sessions_fts_index_path(state_dir);
    let conn = open_or_init_index(&db_path)?;
    recall_sessions_with_conn(conn, sessions, options)
}

/// Recall past sessions using an ephemeral in-memory SQLite FTS5 index,
/// performing zero filesystem writes (used in `--read-only` mode when
/// `state_dir` resides inside the repository).
pub fn recall_sessions_in_memory(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    options: &RecallOptions,
) -> Result<RecallResponse> {
    let sessions = discover_all_sessions(state_dir, host, home_override);
    let conn = open_in_memory_index()?;
    recall_sessions_with_conn(conn, sessions, options)
}

fn recall_sessions_with_conn(
    mut conn: Connection,
    sessions: Vec<ResumableSession>,
    options: &RecallOptions,
) -> Result<RecallResponse> {
    let limit = options.limit.clamp(1, MAX_RECALL_LIMIT);
    let scope_all_repos = matches!(options.scope, RecallScope::AllRepos);
    let sync = sync_index(&mut conn, sessions)?;

    let query_trimmed = options.query.trim();
    if query_trimmed.is_empty() {
        return Ok(RecallResponse {
            query: options.query.clone(),
            scope_all_repos,
            indexed_sessions: sync.indexed_sessions,
            total_matches: 0,
            hits: Vec::new(),
        });
    }

    // Precompute the set of allowed in-scope session_paths FIRST so SQLite
    // filters BEFORE applying LIMIT (preventing unrelated repos from starving
    // CurrentRepo hits and triggering LIKE fallback accurately).
    let matcher = match &options.scope {
        RecallScope::CurrentRepo(ws) => Some(WorkspaceMatcher::new(ws)),
        RecallScope::AllRepos => None,
    };
    let harness_filter = options
        .harness
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty());
    let allowed_paths: Vec<&str> = sync
        .sessions_by_path
        .iter()
        .filter(|(_, session)| {
            if let Some(ref m) = matcher {
                if !m.matches(session) {
                    return false;
                }
            }
            if !options.include_children && session.is_child {
                return false;
            }
            if let Some(h) = harness_filter {
                if !session.source.matches_harness_filter(h) {
                    return false;
                }
            }
            if let Some(since) = options.since_unix_ms {
                if session.updated_unix_ms < since {
                    return false;
                }
            }
            true
        })
        .map(|(path_key, _)| path_key.as_str())
        .collect();

    if allowed_paths.is_empty() {
        return Ok(RecallResponse {
            query: options.query.clone(),
            scope_all_repos,
            indexed_sessions: sync.indexed_sessions,
            total_matches: 0,
            hits: Vec::new(),
        });
    }

    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS allowed_sessions (session_path TEXT PRIMARY KEY);
         DELETE FROM allowed_sessions;",
    )
    .map_err(sql_err)?;
    {
        let tx = conn.transaction().map_err(sql_err)?;
        {
            let mut ins = tx
                .prepare("INSERT OR IGNORE INTO allowed_sessions (session_path) VALUES (?1)")
                .map_err(sql_err)?;
            for path_key in &allowed_paths {
                ins.execute(params![path_key]).map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
    }

    let now_ms = crate::now_unix_ms();
    let content_tokens = extract_fts_content_tokens(query_trimmed);
    let fts_strict_query = fts_quote_tokens(&content_tokens, " ");
    let raw_limit = (limit * 20).clamp(64, 500) as i64;

    // Collect in-scope candidate (session_path, turn_index, bm25_raw, snippet).
    // Stage 1: stopword-filtered strict AND query.
    let mut raw_hits: Vec<(String, usize, f64, String)> = Vec::new();
    let mut seen_turns: HashSet<(String, usize)> = HashSet::new();
    if !fts_strict_query.is_empty() {
        let mut stmt = conn
            .prepare(
                "SELECT exchanges_fts.session_path, exchanges_fts.turn_index,
                        bm25(exchanges_fts, 0.0, 0.0, 2.5, 2.0, 1.0, 0.8) AS rank,
                        snippet(exchanges_fts, -1, '[', ']', '…', 18)
                 FROM exchanges_fts
                 JOIN allowed_sessions a ON a.session_path = exchanges_fts.session_path
                 WHERE exchanges_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )
            .map_err(sql_err)?;
        if let Ok(rows) = stmt.query_map(params![fts_strict_query, raw_limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as usize,
                row.get::<_, f64>(2)?,
                row.get::<_, String>(3)?,
            ))
        }) {
            for (path, turn, bm25_raw, snippet) in rows.flatten() {
                if seen_turns.insert((path.clone(), turn)) {
                    let boosted_bm25 = if bm25_raw < 0.0 {
                        bm25_raw * 1.55
                    } else {
                        -(0.1 * 1.55)
                    };
                    raw_hits.push((path, turn, boosted_bm25, snippet));
                }
            }
        };
    }

    // Stage 2: if fewer than `limit` hits and >= 2 content tokens, run relaxed
    // OR query ranked by BM25 + matched-term quorum boost.
    if raw_hits.len() < limit && content_tokens.len() >= 2 {
        let fts_or_query = fts_quote_tokens(&content_tokens, " OR ");
        let mut stmt = conn
            .prepare(
                "SELECT exchanges_fts.session_path, exchanges_fts.turn_index,
                        bm25(exchanges_fts, 0.0, 0.0, 2.5, 2.0, 1.0, 0.8) AS rank,
                        snippet(exchanges_fts, -1, '[', ']', '…', 18),
                        m.title, e.user_text, e.assistant_text, e.tools_summary
                 FROM exchanges_fts
                 JOIN allowed_sessions a ON a.session_path = exchanges_fts.session_path
                 JOIN sessions_meta m ON m.session_path = exchanges_fts.session_path
                 JOIN session_exchanges e
                   ON e.session_path = exchanges_fts.session_path
                  AND e.turn_index = exchanges_fts.turn_index
                 WHERE exchanges_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )
            .map_err(sql_err)?;
        if let Ok(rows) = stmt.query_map(params![fts_or_query, raw_limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as usize,
                row.get::<_, f64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
            ))
        }) {
            for (path, turn, bm25_raw, snippet, title, user, assistant, tools) in rows.flatten() {
                if !seen_turns.insert((path.clone(), turn)) {
                    continue;
                }
                let combined = format!("{title} {user} {assistant} {tools}").to_ascii_lowercase();
                let matched_terms = content_tokens
                    .iter()
                    .filter(|tok| combined.contains(tok.as_str()))
                    .count();
                let quorum_mult = 1.0 + 0.55 * (matched_terms as f64 / content_tokens.len() as f64);
                let boosted_bm25 = if bm25_raw < 0.0 {
                    bm25_raw * quorum_mult
                } else {
                    -(0.1 * quorum_mult)
                };
                raw_hits.push((path, turn, boosted_bm25, snippet));
            }
        };
    }

    // Literal substring fallback whenever in-scope FTS5 yields zero rows
    // (e.g. code symbols or partial-token queries).
    if raw_hits.is_empty() {
        let escaped = escape_sql_like(&query_trimmed.to_ascii_lowercase());
        let like_pattern = format!("%{escaped}%");
        let mut stmt = conn
            .prepare(
                "SELECT e.session_path, e.turn_index, m.title, e.user_text, e.assistant_text, e.tools_summary
                 FROM session_exchanges e
                 JOIN allowed_sessions a ON a.session_path = e.session_path
                 JOIN sessions_meta m ON m.session_path = e.session_path
                 WHERE LOWER(e.user_text) LIKE ?1 ESCAPE '\\'
                    OR LOWER(e.assistant_text) LIKE ?1 ESCAPE '\\'
                    OR LOWER(e.tools_summary) LIKE ?1 ESCAPE '\\'
                    OR LOWER(m.title) LIKE ?1 ESCAPE '\\'
                 ORDER BY m.updated_unix_ms DESC
                 LIMIT ?2",
            )
            .map_err(sql_err)?;
        if let Ok(rows) = stmt.query_map(params![like_pattern, raw_limit], |row| {
            let path: String = row.get(0)?;
            let turn: i64 = row.get(1)?;
            let title: String = row.get(2)?;
            let user: String = row.get(3)?;
            let assistant: String = row.get(4)?;
            let tools: String = row.get(5)?;
            let snippet = extract_literal_snippet(&user, query_trimmed)
                .or_else(|| extract_literal_snippet(&assistant, query_trimmed))
                .or_else(|| extract_literal_snippet(&tools, query_trimmed))
                .or_else(|| extract_literal_snippet(&title, query_trimmed))
                .unwrap_or_else(|| collapse_oneline(&user, 160));
            Ok((path, turn as usize, -1.0f64, snippet))
        }) {
            for row in rows.flatten() {
                raw_hits.push(row);
            }
        };
    }

    // Deduplicate per session keeping highest score (all rows are already
    // guaranteed in-scope via the `allowed_sessions` join).
    let mut best_per_session: HashMap<String, RecallHit> = HashMap::new();
    for (session_path, turn_index, bm25_raw, snippet) in raw_hits {
        let Some(session) = sync.sessions_by_path.get(&session_path) else {
            continue;
        };

        let score = compute_ranked_score(
            bm25_raw,
            session.updated_unix_ms,
            session.verified_marks,
            now_ms,
        );
        if best_per_session
            .get(&session_path)
            .is_some_and(|prev| prev.score >= score)
        {
            continue;
        }

        let total_exchanges: usize = conn
            .query_row(
                "SELECT total_exchanges FROM sessions_meta WHERE session_path = ?1",
                params![session_path],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or(1)
            .max(1) as usize;

        let (assistant_text, tools_summary, has_error): (String, String, bool) = conn
            .query_row(
                "SELECT assistant_text, tools_summary, has_error
                 FROM session_exchanges
                 WHERE session_path = ?1 AND turn_index = ?2",
                params![session_path, turn_index as i64],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)? != 0,
                    ))
                },
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or_default();

        let opening_raw = if !session.opening_prompt.is_empty() {
            session.opening_prompt.as_str()
        } else {
            session.title.as_str()
        };
        let opening_ask = redact_secrets_preserving_paths(&collapse_oneline(opening_raw, 200));
        let matched_snippet = redact_secrets_preserving_paths(&snippet);
        let assistant_conclusion =
            redact_secrets_preserving_paths(&tail_conclusion(&assistant_text, 240));
        let tools_used = redact_secrets_preserving_paths(&collapse_oneline(&tools_summary, 180));
        let title = redact_secrets_preserving_paths(&session.title);
        let uri = build_turn_uri(&session.id, turn_index.max(1), total_exchanges);

        best_per_session.insert(
            session_path,
            RecallHit {
                session_id: session.id.clone(),
                source: session.source.clone(),
                full_label: session.full_label(),
                path: session.path.clone(),
                workspace: session.workspace.clone(),
                title,
                updated_unix_ms: session.updated_unix_ms,
                opening_ask,
                matched_snippet,
                assistant_conclusion,
                tools_used,
                turn_index: turn_index.max(1),
                total_exchanges,
                verified_marks: session.verified_marks,
                has_error,
                score,
                uri,
            },
        );
    }

    let mut hits: Vec<RecallHit> = best_per_session.into_values().collect();
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.updated_unix_ms.cmp(&a.updated_unix_ms))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    let total_matches = hits.len();
    hits.truncate(limit);

    Ok(RecallResponse {
        query: options.query.clone(),
        scope_all_repos,
        indexed_sessions: sync.indexed_sessions,
        total_matches,
        hits,
    })
}

/// List recent sessions in summary form (`CurrentRepo` by default).
#[allow(clippy::too_many_arguments)]
pub fn list_sessions_summary(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    scope: &RecallScope,
    harness: Option<&str>,
    since_unix_ms: Option<u64>,
    include_children: bool,
    limit: usize,
) -> Result<Vec<SessionSummary>> {
    let limit = limit.clamp(1, MAX_RECALL_LIMIT);
    let sessions = discover_all_sessions(state_dir, host, home_override);
    let matcher = match scope {
        RecallScope::CurrentRepo(ws) => Some(WorkspaceMatcher::new(ws)),
        RecallScope::AllRepos => None,
    };
    let mut out = Vec::new();
    for session in sessions {
        if let Some(ref m) = matcher {
            if !m.matches(&session) {
                continue;
            }
        }
        if !include_children && session.is_child {
            continue;
        }
        if let Some(h) = harness.filter(|h| !h.trim().is_empty()) {
            if !session.source.matches_harness_filter(h) {
                continue;
            }
        }
        if let Some(since) = since_unix_ms {
            if session.updated_unix_ms < since {
                continue;
            }
        }
        let uri = format!("session://{}", session.id);
        out.push(SessionSummary {
            id: session.id.clone(),
            source: session.source.clone(),
            full_label: session.full_label(),
            path: session.path.clone(),
            workspace: session.workspace.clone(),
            title: redact_secrets_preserving_paths(&session.title),
            opening_prompt: redact_secrets_preserving_paths(&session.opening_prompt),
            latest_prompt: redact_secrets_preserving_paths(&session.latest_prompt),
            updated_unix_ms: session.updated_unix_ms,
            turns: session.turns,
            verified_marks: session.verified_marks,
            is_child: session.is_child,
            uri,
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

fn resolve_scoped_session(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    workspace: &Path,
    allow_all_repos: bool,
    session_ref: &str,
) -> Result<ResumableSession> {
    let target = session_ref.trim();
    if target.is_empty() {
        return Err(RuntimeError::Tool(
            "session reference cannot be empty".into(),
        ));
    }
    let scope = if allow_all_repos {
        RecallScope::AllRepos
    } else {
        RecallScope::CurrentRepo(workspace.to_path_buf())
    };
    let sessions = discover_all_sessions(state_dir, host, home_override);
    let mut exact = Vec::new();
    let mut prefix = Vec::new();
    let mut blocked_cross_repo = false;
    for session in sessions {
        let is_exact = session.id == target || session.full_label() == target;
        let is_prefix = !is_exact
            && (session.id.starts_with(target) || session.full_label().starts_with(target));
        if !is_exact && !is_prefix {
            continue;
        }
        if !session_allowed_by_scope(&session, &scope) {
            blocked_cross_repo = true;
            continue;
        }
        if is_exact {
            exact.push(session);
        } else {
            prefix.push(session);
        }
    }
    let mut matches = if !exact.is_empty() { exact } else { prefix };
    match matches.len() {
        0 => {
            if blocked_cross_repo {
                Err(RuntimeError::Tool(format!(
                    "session `{target}` belongs to another repository (pass scope=all to inspect cross-repo sessions)"
                )))
            } else {
                Err(RuntimeError::Tool(format!("session `{target}` not found")))
            }
        }
        1 => matches
            .pop()
            .ok_or_else(|| RuntimeError::Tool(format!("session `{target}` not found"))),
        n => Err(RuntimeError::Tool(format!(
            "session reference `{target}` is ambiguous ({n} matches)"
        ))),
    }
}

/// Produce a deterministic timeline sketch of one session under `max_chars`,
/// keeping exchange 1 + spaced/high-signal middle exchanges (tool/error
/// milestones) + final exchange.
pub fn sketch_session(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    workspace: &Path,
    allow_all_repos: bool,
    session_ref: &str,
    max_chars: usize,
) -> Result<SessionSketch> {
    let session = resolve_scoped_session(
        state_dir,
        host,
        home_override,
        workspace,
        allow_all_repos,
        session_ref,
    )?;
    let exchanges = load_session_exchanges(&session);
    let total_exchanges = exchanges.len();
    let budget = if max_chars == 0 {
        DEFAULT_SKETCH_MAX_CHARS
    } else {
        max_chars
    };

    let selected_indices = select_sketch_indices(&exchanges, 12);
    let mut milestones = Vec::new();
    let mut used = 0usize;
    let mut truncated = selected_indices.len() < total_exchanges;

    for idx in selected_indices {
        let ex = &exchanges[idx];
        let cleaned_user = strip_morpheus_wrappers(&ex.user_text);
        let user_summary = collapse_oneline(&cleaned_user, 220);
        let assistant_summary = tail_conclusion(&ex.assistant_text, 240);
        let tools_used = collapse_oneline(&ex.tools_summary, 140);
        let approx_len = user_summary.len() + assistant_summary.len() + tools_used.len() + 32;
        if !milestones.is_empty() && used + approx_len > budget {
            truncated = true;
            break;
        }
        used += approx_len;
        milestones.push(SketchMilestone {
            turn_index: ex.turn_index,
            user_summary,
            assistant_summary,
            tools_used,
            has_error: ex.has_error,
        });
    }

    Ok(SessionSketch {
        session_id: session.id.clone(),
        full_label: session.full_label(),
        workspace: session.workspace.clone(),
        title: redact_secrets_preserving_paths(&session.title),
        updated_unix_ms: session.updated_unix_ms,
        total_exchanges,
        verified_marks: session.verified_marks,
        milestones,
        truncated,
    })
}

fn select_sketch_indices(exchanges: &[SessionExchange], max_milestones: usize) -> Vec<usize> {
    let n = exchanges.len();
    if n <= max_milestones {
        return (0..n).collect();
    }
    let mut chosen: HashSet<usize> = HashSet::new();
    chosen.insert(0);
    chosen.insert(n - 1);

    // Prioritize error milestones first, then tool-bearing milestones.
    let mut error_indices: Vec<usize> = (1..n - 1).filter(|&i| exchanges[i].has_error).collect();
    let tool_indices: Vec<usize> = (1..n - 1)
        .filter(|&i| !exchanges[i].has_error && !exchanges[i].tools_summary.is_empty())
        .collect();

    for idx in error_indices.drain(..) {
        if chosen.len() >= max_milestones {
            break;
        }
        chosen.insert(idx);
    }

    // Add evenly spaced tool milestones if room remains.
    if chosen.len() < max_milestones && !tool_indices.is_empty() {
        let slots = max_milestones - chosen.len();
        let step = (tool_indices.len() as f64 / slots as f64).max(1.0);
        let mut cursor = 0.0;
        while chosen.len() < max_milestones && (cursor as usize) < tool_indices.len() {
            chosen.insert(tool_indices[cursor as usize]);
            cursor += step;
        }
    }

    // Fill any remaining slots with evenly spaced exchanges.
    if chosen.len() < max_milestones {
        let slots = max_milestones - chosen.len();
        let step = ((n - 2) as f64 / (slots + 1) as f64).max(1.0);
        for k in 1..=slots {
            let idx = ((k as f64 * step).round() as usize).clamp(1, n - 2);
            chosen.insert(idx);
        }
    }

    let mut ordered: Vec<usize> = chosen.into_iter().collect();
    ordered.sort_unstable();
    ordered
}

/// Literal or regex scan inside a single session, secret-redacted and repo-scoped.
#[allow(clippy::too_many_arguments)]
pub fn scan_session(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    workspace: &Path,
    allow_all_repos: bool,
    session_ref: &str,
    query: &str,
    is_regex: bool,
    limit: usize,
) -> Result<SessionScanResult> {
    let session = resolve_scoped_session(
        state_dir,
        host,
        home_override,
        workspace,
        allow_all_repos,
        session_ref,
    )?;
    let query_trimmed = query.trim();
    if query_trimmed.is_empty() {
        return Err(RuntimeError::Tool("scan query cannot be empty".into()));
    }
    let limit = limit.clamp(1, 200);
    let compiled_regex =
        if is_regex {
            Some(Regex::new(query_trimmed).map_err(|err| {
                RuntimeError::Tool(format!("invalid regex {query_trimmed:?}: {err}"))
            })?)
        } else {
            None
        };
    let mut scratch = compiled_regex.as_ref().map(Regex::new_scratch);
    let needle_lower = query_trimmed.to_ascii_lowercase();

    let exchanges = load_session_exchanges(&session);
    let total_exchanges = exchanges.len();
    let mut matches = Vec::new();
    let mut total_matches = 0usize;

    for ex in &exchanges {
        let fields = [
            ("user", ex.user_text.as_str()),
            ("assistant", ex.assistant_text.as_str()),
            ("tools", ex.tools_summary.as_str()),
            ("thought", ex.thought_text.as_str()),
        ];
        for (role, text) in fields {
            if text.is_empty() {
                continue;
            }
            let matched_line =
                if let (Some(re), Some(sc)) = (compiled_regex.as_ref(), scratch.as_mut()) {
                    text.lines().find(|line| re.is_match_with_scratch(line, sc))
                } else {
                    text.lines()
                        .find(|line| line.to_ascii_lowercase().contains(&needle_lower))
                };
            if let Some(line) = matched_line {
                total_matches += 1;
                if matches.len() < limit {
                    let snippet = if is_regex {
                        collapse_oneline(line, 220)
                    } else {
                        extract_literal_snippet(line, query_trimmed)
                            .unwrap_or_else(|| collapse_oneline(line, 220))
                    };
                    matches.push(SessionScanMatch {
                        turn_index: ex.turn_index,
                        role: role.to_string(),
                        snippet: redact_secrets_preserving_paths(&snippet),
                        has_error: ex.has_error,
                        uri: format!("session://{}/turns/{}", session.id, ex.turn_index),
                    });
                }
            }
        }
    }

    Ok(SessionScanResult {
        session_id: session.id.clone(),
        full_label: session.full_label(),
        query: query.to_string(),
        is_regex,
        total_exchanges,
        total_matches,
        matches,
    })
}

/// Retrieve a 1-based inclusive window of exchanges from a single session,
/// secret-redacted and bounded by `max_chars`.
#[allow(clippy::too_many_arguments)]
pub fn get_session_turns(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    workspace: &Path,
    allow_all_repos: bool,
    session_ref: &str,
    from_turn: usize,
    to_turn: usize,
    include_tools: bool,
    include_thought: bool,
    max_chars: usize,
) -> Result<SessionTurnsView> {
    let session = resolve_scoped_session(
        state_dir,
        host,
        home_override,
        workspace,
        allow_all_repos,
        session_ref,
    )?;
    let exchanges = load_session_exchanges(&session);
    let total_exchanges = exchanges.len();
    let budget = if max_chars == 0 {
        DEFAULT_TURNS_MAX_CHARS
    } else {
        max_chars
    };
    if total_exchanges == 0 {
        return Ok(SessionTurnsView {
            session_id: session.id.clone(),
            full_label: session.full_label(),
            workspace: session.workspace.clone(),
            from_turn: 0,
            to_turn: 0,
            total_exchanges: 0,
            verified_marks: session.verified_marks,
            exchanges: Vec::new(),
            truncated: false,
        });
    }

    let start = from_turn.max(1).min(total_exchanges);
    let end = to_turn.max(start).min(total_exchanges);
    let mut selected = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;

    for ex in &exchanges[(start - 1)..end] {
        let mut item = SessionExchange {
            turn_index: ex.turn_index,
            user_text: ex.user_text.clone(),
            assistant_text: ex.assistant_text.clone(),
            tools_summary: if include_tools {
                ex.tools_summary.clone()
            } else {
                String::new()
            },
            thought_text: if include_thought {
                ex.thought_text.clone()
            } else {
                String::new()
            },
            has_error: ex.has_error,
        };
        let item_len = item.user_text.len()
            + item.assistant_text.len()
            + item.tools_summary.len()
            + item.thought_text.len()
            + 32;
        if used + item_len > budget {
            let remaining = budget.saturating_sub(used);
            if selected.is_empty() && remaining > 64 {
                // Clamp the first requested turn so callers always get content.
                let half = remaining / 2;
                item.user_text = clamp_chars(&item.user_text, half);
                item.assistant_text =
                    clamp_chars(&item.assistant_text, remaining.saturating_sub(half));
                item.tools_summary = clamp_chars(&item.tools_summary, 256);
                item.thought_text = clamp_chars(&item.thought_text, 256);
                selected.push(item);
            }
            truncated = true;
            break;
        }
        used += item_len;
        selected.push(item);
    }

    Ok(SessionTurnsView {
        session_id: session.id.clone(),
        full_label: session.full_label(),
        workspace: session.workspace.clone(),
        from_turn: start,
        to_turn: selected.last().map(|e| e.turn_index).unwrap_or(start),
        total_exchanges,
        verified_marks: session.verified_marks,
        exchanges: selected,
        truncated,
    })
}

/// Return `(score, matched_snippet)` per session path for TUI `/resume` reuse.
pub fn search_session_snippets(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    query: &str,
    workspace_filter: Option<&Path>,
    limit: usize,
) -> Result<HashMap<PathBuf, (f64, String)>> {
    let scope = match workspace_filter {
        Some(ws) => RecallScope::CurrentRepo(ws.to_path_buf()),
        None => RecallScope::AllRepos,
    };
    let response = recall_sessions(
        state_dir,
        host,
        home_override,
        &RecallOptions {
            query: query.to_string(),
            scope,
            harness: None,
            since_unix_ms: None,
            include_children: true,
            limit: limit.clamp(1, MAX_RECALL_LIMIT),
        },
    )?;
    let mut map = HashMap::with_capacity(response.hits.len());
    for hit in response.hits {
        map.insert(hit.path, (hit.score, hit.matched_snippet));
    }
    Ok(map)
}

fn escape_sql_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn extract_literal_snippet(text: &str, query: &str) -> Option<String> {
    let lower_text = text.to_ascii_lowercase();
    let lower_query = query.to_ascii_lowercase();
    let pos = lower_text.find(&lower_query)?;
    // Map byte offset safely to char boundaries.
    let mut start = pos.saturating_sub(60);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (pos + lower_query.len() + 100).min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    let mut slice = collapse_oneline(&text[start..end], 220);
    if start > 0 {
        slice.insert(0, '…');
    }
    if end < text.len() {
        slice.push('…');
    }
    Some(slice)
}

fn collapse_oneline(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    clamp_chars(&collapsed, max_chars)
}

fn tail_conclusion(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let mut out = String::with_capacity(max_chars + 4);
    out.push('…');
    out.extend(collapsed.chars().skip(count - keep));
    out
}

fn clamp_chars(text: &str, max_chars: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::{
        append_morpheus_transcript_turn, append_morpheus_transcript_turn_rich,
        morpheus_ledger_path, record_morpheus_session_workspace, PreviewRole, ReplayToolCall,
    };

    #[test]
    fn recall_enforces_repo_privacy_verified_mark_boost_incremental_sync_and_redaction() {
        let root = crate::test_support::temp_dir("session-recall-core");
        let state = root.join("state");
        let home = root.join("home");
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        // Session 1 (repo_a, unmarked) discussing `quantum_wal_checkpoint`.
        record_morpheus_session_workspace(&state, "host", "unmarked", &repo_a).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "unmarked",
            PreviewRole::User,
            None,
            "Debug quantum_wal_checkpoint in /home/alice/repo-a/src/wal.rs with token=ghp_1234567890abcdefghijklmnopQRSTUV",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "unmarked",
            PreviewRole::Assistant,
            Some("morpheus"),
            "Found the quantum_wal_checkpoint lock ordering issue.",
        )
        .unwrap();

        // Session 2 (repo_a, 2 verified marks) discussing the same topic.
        record_morpheus_session_workspace(&state, "host", "marked", &repo_a).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "marked",
            PreviewRole::User,
            None,
            "Debug quantum_wal_checkpoint in /home/alice/repo-a/src/wal.rs",
        )
        .unwrap();
        append_morpheus_transcript_turn_rich(
            &state,
            "host",
            "marked",
            PreviewRole::Assistant,
            Some("morpheus"),
            "Resolved quantum_wal_checkpoint deadlock cleanly.",
            &[ReplayToolCall {
                tool: "bash".into(),
                summary: "cargo test wal".into(),
                is_error: false,
                duration_ms: Some(120),
            }],
            None,
            Some("Checked lock acquisition order."),
        )
        .unwrap();
        let ledger_marked = morpheus_ledger_path(&state, "host", "marked");
        std::fs::create_dir_all(ledger_marked.parent().unwrap()).unwrap();
        std::fs::write(
            &ledger_marked,
            concat!(
                "{\"seq\":1,\"kind\":\"MarkRecorded\",\"mark_state\":\"Marked\",\"mark\":{\"claim\":\"wal fixed\"}}\n",
                "{\"seq\":2,\"kind\":\"MarkRecorded\",\"mark_state\":\"Marked\",\"mark\":{\"claim\":\"tests green\"}}\n",
            ),
        )
        .unwrap();

        // Session 3 (repo_b, unrelated repo) with the same keyword.
        record_morpheus_session_workspace(&state, "host", "other-repo", &repo_b).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "other-repo",
            PreviewRole::User,
            None,
            "Unrelated repo quantum_wal_checkpoint private notes",
        )
        .unwrap();

        // 1. Default CurrentRepo privacy boundary excludes repo_b; Verified-Mark boost ranks `marked` first.
        let resp = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions::for_repo("quantum_wal_checkpoint", &repo_a),
        )
        .unwrap();
        assert_eq!(resp.hits.len(), 2);
        assert!(
            resp.hits.iter().all(|h| h.session_id != "other-repo"),
            "CurrentRepo must never leak unrelated repo sessions"
        );
        assert_eq!(resp.hits[0].session_id, "marked");
        assert_eq!(resp.hits[0].verified_marks, 2);
        assert!(resp.hits[0].uri.starts_with("session://marked/turns/"));

        // Secrets redacted while filesystem path preserved.
        let full_text = resp.format_full();
        assert!(!full_text.contains("ghp_1234567890"));
        assert!(full_text.contains("/home/alice/repo-a/src/wal.rs"));
        assert!(resp.format_oneline().contains("session://marked/turns/"));

        // 2. AllRepos explicitly includes repo_b.
        let all_resp = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions {
                query: "quantum_wal_checkpoint".into(),
                scope: RecallScope::AllRepos,
                harness: None,
                since_unix_ms: None,
                include_children: false,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(all_resp.hits.len(), 3);
        assert!(all_resp.hits.iter().any(|h| h.session_id == "other-repo"));

        // 3. Incremental update + pruning: append new turn to `unmarked` and remove `other-repo`.
        append_morpheus_transcript_turn(
            &state,
            "host",
            "unmarked",
            PreviewRole::User,
            None,
            "Now investigate zebra_unique_token_99",
        )
        .unwrap();
        std::fs::remove_file(crate::sessions::morpheus_transcript_path(
            &state,
            "host",
            "other-repo",
        ))
        .unwrap();
        let after_update = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions::for_repo("zebra_unique_token_99", &repo_a),
        )
        .unwrap();
        assert_eq!(after_update.hits.len(), 1);
        assert_eq!(after_update.hits[0].session_id, "unmarked");
        assert_eq!(after_update.hits[0].turn_index, 2);

        let after_prune = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions {
                query: "quantum_wal_checkpoint".into(),
                scope: RecallScope::AllRepos,
                harness: None,
                since_unix_ms: None,
                include_children: false,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(after_prune.hits.len(), 2);

        // 4. Self-healing on corrupt SQLite DB.
        let db_path = sessions_fts_index_path(&state);
        std::fs::write(&db_path, b"not a valid sqlite database!!!").unwrap();
        let healed = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions::for_repo("zebra_unique_token_99", &repo_a),
        )
        .unwrap();
        assert_eq!(healed.hits.len(), 1);

        // 5. search_session_snippets returns map keyed by session path.
        let snippets = search_session_snippets(
            &state,
            "host",
            Some(&home),
            "quantum_wal_checkpoint",
            Some(&repo_a),
            10,
        )
        .unwrap();
        assert_eq!(snippets.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn progressive_disclosure_sketch_scan_and_turns_enforce_repo_boundary() {
        let root = crate::test_support::temp_dir("session-recall-progressive");
        let state = root.join("state");
        let home = root.join("home");
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        record_morpheus_session_workspace(&state, "host", "long-tab", &repo_a).unwrap();
        for i in 1..=15 {
            append_morpheus_transcript_turn(
                &state,
                "host",
                "long-tab",
                PreviewRole::User,
                None,
                &format!("Step {i}: work on module_{i} with key=sk-proj-secret{i}abcdef123456"),
            )
            .unwrap();
            let is_err = i == 7;
            let tools = if i == 7 || i == 10 {
                vec![ReplayToolCall {
                    tool: "bash".into(),
                    summary: format!("cargo test step_{i}"),
                    is_error: is_err,
                    duration_ms: Some(50),
                }]
            } else {
                Vec::new()
            };
            append_morpheus_transcript_turn_rich(
                &state,
                "host",
                "long-tab",
                PreviewRole::Assistant,
                Some("morpheus"),
                &format!("Completed step {i} with marker ERR_{i}00."),
                &tools,
                None,
                Some(&format!("Internal thought for step {i}")),
            )
            .unwrap();
        }

        // Unrelated repo session must be refused unless allow_all_repos = true.
        record_morpheus_session_workspace(&state, "host", "secret-b", &repo_b).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "secret-b",
            PreviewRole::User,
            None,
            "Repo B",
        )
        .unwrap();
        assert!(sketch_session(
            &state,
            "host",
            Some(&home),
            &repo_a,
            false,
            "secret-b",
            2000
        )
        .is_err());
        assert!(
            sketch_session(&state, "host", Some(&home), &repo_a, true, "secret-b", 2000).is_ok()
        );

        // Sketch keeps exchange 1, error milestone 7, and final exchange 15.
        let sketch = sketch_session(
            &state,
            "host",
            Some(&home),
            &repo_a,
            false,
            "long-tab",
            4000,
        )
        .unwrap();
        assert_eq!(sketch.total_exchanges, 15);
        assert_eq!(sketch.milestones.first().unwrap().turn_index, 1);
        assert!(sketch
            .milestones
            .iter()
            .any(|m| m.turn_index == 7 && m.has_error));
        assert_eq!(sketch.milestones.last().unwrap().turn_index, 15);
        assert!(!sketch.format_text().contains("sk-proj-secret"));

        // Literal & regex scan inside one session.
        let lit = scan_session(
            &state,
            "host",
            Some(&home),
            &repo_a,
            false,
            "long-tab",
            "module_11",
            false,
            10,
        )
        .unwrap();
        assert_eq!(lit.matches.len(), 1);
        assert_eq!(lit.matches[0].turn_index, 11);

        let rx = scan_session(
            &state,
            "host",
            Some(&home),
            &repo_a,
            false,
            "long-tab",
            "ERR_1[2-4]00",
            true,
            10,
        )
        .unwrap();
        assert_eq!(rx.matches.len(), 3);

        // 1-based inclusive turns window with tools/thought toggles.
        let turns_no_extras = get_session_turns(
            &state,
            "host",
            Some(&home),
            &repo_a,
            false,
            "long-tab",
            7,
            8,
            false,
            false,
            8000,
        )
        .unwrap();
        assert_eq!(turns_no_extras.exchanges.len(), 2);
        assert!(turns_no_extras.exchanges[0].tools_summary.is_empty());
        assert!(turns_no_extras.exchanges[0].thought_text.is_empty());

        let turns_with_extras = get_session_turns(
            &state,
            "host",
            Some(&home),
            &repo_a,
            false,
            "long-tab",
            7,
            7,
            true,
            true,
            8000,
        )
        .unwrap();
        assert!(turns_with_extras.exchanges[0]
            .tools_summary
            .contains("cargo test step_7"));
        assert!(turns_with_extras.exchanges[0]
            .thought_text
            .contains("Internal thought for step 7"));
        assert!(!turns_with_extras.format_text().contains("sk-proj-secret"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sqlite_wal_concurrency_and_corruption_recovery_never_unlinks_on_busy() {
        let root = crate::test_support::temp_dir("sqlite-wal-safety");
        let db_path = root.join(".morpheus").join("sessions_fts.sqlite");

        // 1. Concurrent fresh-DB initialization (user_version == 0) succeeds safely.
        let mut handles = Vec::new();
        for _ in 0..6 {
            let p = db_path.clone();
            handles.push(std::thread::spawn(move || open_or_init_index(&p)));
        }
        for h in handles {
            let conn = h
                .join()
                .expect("thread")
                .expect("concurrent init must succeed");
            let ver: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, SESSION_RECALL_SCHEMA_VERSION);
        }

        // 2. Holding an exclusive lock on a valid DB must NOT delete or corrupt the file.
        {
            let lock_conn = Connection::open(&db_path).unwrap();
            lock_conn
                .execute(
                    "INSERT INTO sessions_meta (session_path, search_path, session_id, source, source_label, title, opening_prompt, latest_prompt, workspace, is_child, updated_unix_ms, verified_marks, mtime_ms, size_bytes, total_exchanges)
                     VALUES ('p1','p1','id1','morpheus','id1','t','o','l',NULL,0,1,0,1,1,1)",
                    [],
                )
                .unwrap();
            // Verify corrupt FTS shadow table is detected by the exchanges_fts integrity probe.
            lock_conn
                .execute_batch("DROP TABLE exchanges_fts_data;")
                .unwrap();
        }
        let recovered = open_or_init_index(&db_path).expect("corrupt FTS must rebuild cleanly");
        let _: Option<i64> = recovered
            .query_row("SELECT rowid FROM exchanges_fts LIMIT 1", [], |r| r.get(0))
            .optional()
            .unwrap();
        drop(recovered);

        // 3. Corrupt file header (NotADatabase) rebuilds cleanly and removes lockfile.
        std::fs::write(&db_path, b"not a valid sqlite database header!!!").unwrap();
        let rebuilt = open_or_init_index(&db_path).expect("NotADatabase must rebuild");
        let ver: i64 = rebuilt
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SESSION_RECALL_SCHEMA_VERSION);
        let lock_path = PathBuf::from(format!("{}.lock", db_path.display()));
        assert!(!lock_path.exists(), "rebuild lockfile must be cleaned up");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scoped_sql_prevents_limit_starvation_triggers_in_scope_like_and_matching_column_snippet() {
        let root = crate::test_support::temp_dir("recall-scoping-snippets");
        let state = root.join("state");
        let home = root.join("home");
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        // Populate 80 sessions in repo_b matching `starvation_token` (exceeding raw_limit=64).
        for i in 0..80 {
            let tab = format!("b-tab-{i:03}");
            record_morpheus_session_workspace(&state, "host", &tab, &repo_b).unwrap();
            append_morpheus_transcript_turn(
                &state,
                "host",
                &tab,
                PreviewRole::User,
                None,
                "starvation_token starvation_token starvation_token in unrelated repo_b",
            )
            .unwrap();
        }

        // Populate 1 session in repo_a where the match is ONLY in assistant_text.
        record_morpheus_session_workspace(&state, "host", "a-target", &repo_a).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "a-target",
            PreviewRole::User,
            None,
            "Investigate performance regression in parser",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "a-target",
            PreviewRole::Assistant,
            Some("morpheus"),
            "Found root cause: starvation_token caused lock contention in assistant reply.",
        )
        .unwrap();

        // 1. CurrentRepo(repo_a) with limit=1 must NOT be starved by 80 repo_b hits,
        // and snippet() must highlight the matching assistant_text column!
        let resp = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions {
                query: "starvation_token".into(),
                scope: RecallScope::CurrentRepo(repo_a.clone()),
                harness: None,
                since_unix_ms: None,
                include_children: false,
                limit: 1,
            },
        )
        .unwrap();
        assert_eq!(
            resp.hits.len(),
            1,
            "repo_a hit must not be starved by repo_b"
        );
        assert_eq!(resp.hits[0].session_id, "a-target");
        assert!(
            resp.hits[0].matched_snippet.contains("[starvation_token]"),
            "snippet(-1) must extract from matching assistant_text column: {}",
            resp.hits[0].matched_snippet
        );

        // 2. Partial substring query triggers in-scope LIKE fallback even when repo_b has noise.
        let like_resp = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions::for_repo("lock content", &repo_a),
        )
        .unwrap();
        assert_eq!(like_resp.hits.len(), 1);
        assert_eq!(like_resp.hits[0].session_id, "a-target");

        // 3. Qwen harness filter accepts both `qwen` and `qwen-code`.
        let qwen_dir = home
            .join(".qwen")
            .join("projects")
            .join("-home-test-repo")
            .join("chats");
        std::fs::create_dir_all(&qwen_dir).unwrap();
        std::fs::write(
            qwen_dir.join("qwen-1.jsonl"),
            format!(
                "{{\"type\":\"user\",\"sessionId\":\"qwen-1\",\"cwd\":{:?},\"message\":{{\"role\":\"user\",\"parts\":[{{\"text\":\"qwen_alias_probe_xyz\"}}]}}}}\n",
                repo_a.display().to_string()
            ),
        )
        .unwrap();
        let qwen_list = list_sessions_summary(
            &state,
            "host",
            Some(&home),
            &RecallScope::AllRepos,
            Some("qwen"),
            None,
            false,
            10,
        )
        .unwrap();
        assert!(qwen_list.iter().any(|s| s.source == SessionSource::Qwen));
        let qwen_recall = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions {
                query: "qwen_alias_probe_xyz".into(),
                scope: RecallScope::AllRepos,
                harness: Some("qwen".into()),
                since_unix_ms: None,
                include_children: false,
                limit: 5,
            },
        )
        .unwrap();
        assert_eq!(qwen_recall.hits.len(), 1);
        assert_eq!(qwen_recall.hits[0].source, SessionSource::Qwen);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_word_conversational_query_relaxes_via_fts5_with_quorum_boost() {
        let root = crate::test_support::temp_dir("session-recall-relax");
        let state = root.join("state");
        let home = root.join("home");
        let repo = root.join("repo-tower");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        // Session A mentions "tower" and "dropping" (not the literal phrase "why did we drop tower").
        record_morpheus_session_workspace(&state, "host", "drop-tower-decision", &repo).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "drop-tower-decision",
            PreviewRole::User,
            None,
            "Should we remove the tower middleware layer?",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "drop-tower-decision",
            PreviewRole::Assistant,
            Some("morpheus"),
            "Yes, dropping tower cut compile time by 40% and simplified the HTTP client.",
        )
        .unwrap();
        // Session B mentions only unrelated text.
        record_morpheus_session_workspace(&state, "host", "unrelated-session", &repo).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "unrelated-session",
            PreviewRole::User,
            None,
            "Fix typo in README",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "unrelated-session",
            PreviewRole::Assistant,
            Some("morpheus"),
            "Fixed the typo.",
        )
        .unwrap();

        let resp = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions::for_repo("why did we drop tower", &repo),
        )
        .unwrap();
        assert_eq!(resp.hits.len(), 1, "expected 1 hit, got {:?}", resp.hits);
        assert_eq!(resp.hits[0].session_id, "drop-tower-decision");
        assert!(
            resp.hits[0]
                .matched_snippet
                .to_ascii_lowercase()
                .contains("tower"),
            "expected FTS5 snippet highlighting tower: {}",
            resp.hits[0].matched_snippet
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage1_strict_and_outranks_stage2_partial_or() {
        let root = crate::test_support::temp_dir("session-recall-and-vs-or");
        let state = root.join("state");
        let home = root.join("home");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        // Add unrelated background sessions so FTS5 BM25 IDF is positive.
        for i in 0..5 {
            let sid = format!("bg-session-{i}");
            record_morpheus_session_workspace(&state, "host", &sid, &repo).unwrap();
            append_morpheus_transcript_turn(
                &state,
                "host",
                &sid,
                PreviewRole::User,
                None,
                &format!("Refactor database migration helper number {i}."),
            )
            .unwrap();
            append_morpheus_transcript_turn(
                &state,
                "host",
                &sid,
                PreviewRole::Assistant,
                Some("morpheus"),
                &format!("Completed migration cleanup {i}."),
            )
            .unwrap();
        }

        // Session A: strict AND match containing both "quantum" and "stabilizer".
        record_morpheus_session_workspace(&state, "host", "strict-and-session", &repo).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "strict-and-session",
            PreviewRole::User,
            None,
            "Configure the quantum stabilizer parameters.",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "strict-and-session",
            PreviewRole::Assistant,
            Some("morpheus"),
            "Updated quantum stabilizer settings.",
        )
        .unwrap();

        // Session B: partial OR match repeating "quantum" heavily without "stabilizer".
        record_morpheus_session_workspace(&state, "host", "partial-or-session", &repo).unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "partial-or-session",
            PreviewRole::User,
            None,
            "quantum quantum quantum quantum quantum",
        )
        .unwrap();
        append_morpheus_transcript_turn(
            &state,
            "host",
            "partial-or-session",
            PreviewRole::Assistant,
            Some("morpheus"),
            "quantum quantum quantum notes",
        )
        .unwrap();

        let resp = recall_sessions(
            &state,
            "host",
            Some(&home),
            &RecallOptions::for_repo("quantum stabilizer", &repo),
        )
        .unwrap();
        assert!(
            resp.hits.len() >= 2,
            "expected both sessions: {:?}",
            resp.hits
        );
        assert_eq!(
            resp.hits[0].session_id, "strict-and-session",
            "Stage-1 strict AND hit must outrank Stage-2 partial OR hit: {:?}",
            resp.hits
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
