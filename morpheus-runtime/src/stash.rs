//! Durable, cross-project intent stash queue backed by SQLite WAL.
//!
//! Designed for zero-daemon concurrent access across multiple Morpheus panes,
//! worktrees, headless CLI drains, and the opt-in phone remote bridge.
//!
//! Key guarantees:
//! - Every stashed message is persisted atomically before confirmation.
//! - Same-session items drain strictly FIFO; if one fails or blocks, subsequent
//!   items in that session lane pause automatically instead of trampling a
//!   broken state.
//! - Different projects and `new_worktree` items form independent lanes that
//!   keep draining in parallel.
//! - Stale claims left behind by a crashed process are reaped automatically.

use crate::error::{Result, RuntimeError};
use crate::trust::is_workspace_trusted;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Optional environment override for the stash database path (used in tests).
pub const STASH_DB_ENV: &str = "MORPHEUS_STASH_DB";

static ID_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StashSource {
    TuiVoice,
    TuiKey,
    Phone,
    Cli,
}

impl StashSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TuiVoice => "tui_voice",
            Self::TuiKey => "tui_key",
            Self::Phone => "phone",
            Self::Cli => "cli",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "tui_voice" => Self::TuiVoice,
            "tui_key" => Self::TuiKey,
            "phone" => Self::Phone,
            _ => Self::Cli,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StashTargetMode {
    CurrentSession,
    Session(String),
    NewWorktree,
}

impl StashTargetMode {
    pub fn encode(&self) -> String {
        match self {
            Self::CurrentSession => "current_session".to_string(),
            Self::Session(id) => format!("session:{id}"),
            Self::NewWorktree => "new_worktree".to_string(),
        }
    }

    pub fn decode(raw: &str) -> Self {
        if let Some(id) = raw.strip_prefix("session:") {
            Self::Session(id.to_string())
        } else if raw == "new_worktree" {
            Self::NewWorktree
        } else {
            Self::CurrentSession
        }
    }

    pub fn is_new_worktree(&self) -> bool {
        matches!(self, Self::NewWorktree)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StashState {
    Queued,
    Claimed,
    Running,
    Paused,
    Done,
    Failed,
    Canceled,
}

impl StashState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Claimed => "claimed",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "queued" => Self::Queued,
            "claimed" => Self::Claimed,
            "running" => Self::Running,
            "paused" => Self::Paused,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "canceled" => Self::Canceled,
            _ => Self::Queued,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Canceled)
    }
}

/// Optional structured control-plane actions attached to a stashed intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StashAction {
    NewWorktree { name: String },
    SwapHarness { harness: String },
    SlashCommand { command: String },
    Prompt { text: String },
}

/// A persisted intent row in `stash.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StashItem {
    pub id: String,
    pub sort_order: i64,
    pub created_at_ms: i64,
    pub source: StashSource,
    pub target_repo: PathBuf,
    pub target_mode: StashTargetMode,
    pub target_worktree: Option<String>,
    pub target_harness: Option<String>,
    pub spawn_headless: bool,
    pub raw_text: String,
    pub cleaned_text: String,
    pub actions: Vec<StashAction>,
    pub state: StashState,
    pub claimed_by_pid: Option<u32>,
    pub claimed_at_ms: Option<i64>,
    pub pause_reason: Option<String>,
    pub completed_at_ms: Option<i64>,
    pub result_summary: Option<String>,
}

/// Draft used to enqueue a new stash item.
#[derive(Debug, Clone)]
pub struct StashDraft {
    pub source: StashSource,
    pub target_repo: PathBuf,
    pub target_mode: StashTargetMode,
    pub target_worktree: Option<String>,
    pub target_harness: Option<String>,
    pub spawn_headless: bool,
    pub raw_text: String,
    pub cleaned_text: String,
    pub actions: Vec<StashAction>,
}

impl StashDraft {
    pub fn simple(repo: impl Into<PathBuf>, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            source: StashSource::Cli,
            target_repo: repo.into(),
            target_mode: StashTargetMode::CurrentSession,
            target_worktree: None,
            target_harness: None,
            spawn_headless: false,
            raw_text: text.clone(),
            cleaned_text: text,
            actions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StashFilter {
    pub repo: Option<PathBuf>,
    pub include_terminal: bool,
    pub limit: Option<usize>,
}

/// Resolve the default path for `stash.db`.
pub fn default_stash_db_path() -> Result<PathBuf> {
    if let Some(override_path) = std::env::var_os(STASH_DB_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(override_path));
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("morpheus").join("stash.db"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("morpheus")
            .join("stash.db"));
    }
    Err(RuntimeError::Adapter(
        "could not resolve state directory for stash.db".into(),
    ))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn canonical_repo_str(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn next_id(now_ms: i64) -> String {
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed) & 0xffff;
    let pid = std::process::id() & 0xffff;
    format!("{now_ms:013x}-{pid:04x}-{seq:04x}")
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill(pid, 0) performs only existence/permission check and sends no signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn sql_err(err: rusqlite::Error) -> RuntimeError {
    RuntimeError::Adapter(format!("stash db error: {err}"))
}

/// Handle to the SQLite WAL stash database.
pub struct StashStore {
    conn: Connection,
    path: PathBuf,
}

impl StashStore {
    pub fn open_default() -> Result<Self> {
        let path = default_stash_db_path()?;
        Self::open(&path)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).map_err(sql_err)?;
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(sql_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS stash_items (
                 id              TEXT PRIMARY KEY,
                 sort_order      INTEGER NOT NULL,
                 created_at_ms   INTEGER NOT NULL,
                 source          TEXT NOT NULL,
                 target_repo     TEXT NOT NULL,
                 target_mode     TEXT NOT NULL,
                 target_worktree TEXT,
                 target_harness  TEXT,
                 spawn_headless  INTEGER NOT NULL DEFAULT 0,
                 raw_text        TEXT NOT NULL,
                 cleaned_text    TEXT NOT NULL,
                 actions_json    TEXT NOT NULL DEFAULT '[]',
                 state           TEXT NOT NULL,
                 claimed_by_pid  INTEGER,
                 claimed_at_ms   INTEGER,
                 pause_reason    TEXT,
                 completed_at_ms INTEGER,
                 result_summary  TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_stash_drain
                 ON stash_items(target_repo, state, sort_order, id);",
        )
        .map_err(sql_err)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Persist a new intent durably to the stash queue.
    pub fn enqueue(&self, draft: StashDraft) -> Result<StashItem> {
        let now = now_ms();
        let id = next_id(now);
        let repo_str = canonical_repo_str(&draft.target_repo);
        let mode_str = draft.target_mode.encode();
        let actions_json = serde_json::to_string(&draft.actions)
            .map_err(|e| RuntimeError::Adapter(format!("serialize stash actions: {e}")))?;

        self.conn
            .execute(
                "INSERT INTO stash_items (
                    id, sort_order, created_at_ms, source, target_repo, target_mode,
                    target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                    actions_json, state
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    id,
                    now,
                    now,
                    draft.source.as_str(),
                    repo_str,
                    mode_str,
                    draft.target_worktree,
                    draft.target_harness,
                    if draft.spawn_headless { 1i64 } else { 0i64 },
                    draft.raw_text,
                    draft.cleaned_text,
                    actions_json,
                    StashState::Queued.as_str(),
                ],
            )
            .map_err(sql_err)?;

        self.get(&id)?
            .ok_or_else(|| RuntimeError::Adapter("inserted stash item missing".into()))
    }

    pub fn get(&self, id: &str) -> Result<Option<StashItem>> {
        self.conn
            .query_row(
                "SELECT id, sort_order, created_at_ms, source, target_repo, target_mode,
                        target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                        actions_json, state, claimed_by_pid, claimed_at_ms, pause_reason,
                        completed_at_ms, result_summary
                 FROM stash_items WHERE id = ?1",
                params![id],
                row_to_item,
            )
            .optional()
            .map_err(sql_err)
    }

    pub fn list(&self, filter: &StashFilter) -> Result<Vec<StashItem>> {
        let repo_str = filter.repo.as_deref().map(canonical_repo_str);
        let limit = filter.limit.unwrap_or(200) as i64;
        let sql = match (repo_str.is_some(), filter.include_terminal) {
            (true, true) => {
                "SELECT id, sort_order, created_at_ms, source, target_repo, target_mode,
                        target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                        actions_json, state, claimed_by_pid, claimed_at_ms, pause_reason,
                        completed_at_ms, result_summary
                 FROM stash_items
                 WHERE target_repo = ?1
                 ORDER BY sort_order ASC, id ASC LIMIT ?2"
            }
            (true, false) => {
                "SELECT id, sort_order, created_at_ms, source, target_repo, target_mode,
                        target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                        actions_json, state, claimed_by_pid, claimed_at_ms, pause_reason,
                        completed_at_ms, result_summary
                 FROM stash_items
                 WHERE target_repo = ?1
                   AND state IN ('queued', 'claimed', 'running', 'paused')
                 ORDER BY sort_order ASC, id ASC LIMIT ?2"
            }
            (false, true) => {
                "SELECT id, sort_order, created_at_ms, source, target_repo, target_mode,
                        target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                        actions_json, state, claimed_by_pid, claimed_at_ms, pause_reason,
                        completed_at_ms, result_summary
                 FROM stash_items
                 ORDER BY sort_order ASC, id ASC LIMIT ?1"
            }
            (false, false) => {
                "SELECT id, sort_order, created_at_ms, source, target_repo, target_mode,
                        target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                        actions_json, state, claimed_by_pid, claimed_at_ms, pause_reason,
                        completed_at_ms, result_summary
                 FROM stash_items
                 WHERE state IN ('queued', 'claimed', 'running', 'paused')
                 ORDER BY sort_order ASC, id ASC LIMIT ?1"
            }
        };

        let mut stmt = self.conn.prepare(sql).map_err(sql_err)?;
        let rows = if let Some(ref repo) = repo_str {
            stmt.query_map(params![repo, limit], row_to_item)
                .map_err(sql_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sql_err)?
        } else {
            stmt.query_map(params![limit], row_to_item)
                .map_err(sql_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sql_err)?
        };
        Ok(rows)
    }

    pub fn count_pending(&self, repo: Option<&Path>) -> Result<usize> {
        let count: i64 = if let Some(repo) = repo {
            let repo_str = canonical_repo_str(repo);
            self.conn
                .query_row(
                    "SELECT COUNT(*) FROM stash_items
                     WHERE target_repo = ?1 AND state IN ('queued', 'paused')",
                    params![repo_str],
                    |r| r.get(0),
                )
                .map_err(sql_err)?
        } else {
            self.conn
                .query_row(
                    "SELECT COUNT(*) FROM stash_items
                     WHERE state IN ('queued', 'paused')",
                    [],
                    |r| r.get(0),
                )
                .map_err(sql_err)?
        };
        Ok(count.max(0) as usize)
    }

    /// Atomically claim the next runnable item for `repo` (and optional `session_id`).
    ///
    /// Enforces:
    /// - Reaps stale claims from dead PIDs first.
    /// - If `require_trusted` is true and `repo` is not trusted, pauses queued items
    ///   with `untrusted_workspace` instead of claiming them.
    /// - Never claims a `current_session` / `session:<id>` item if an earlier item in
    ///   that same lane is currently `claimed`, `running`, or `paused`.
    pub fn claim_next(
        &mut self,
        repo: &Path,
        session_id: Option<&str>,
        allow_new_worktree: bool,
        require_trusted: bool,
    ) -> Result<Option<StashItem>> {
        let _ = self.reap_stale_claims()?;
        let repo_str = canonical_repo_str(repo);
        let now = now_ms();
        let pid = std::process::id() as i64;

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sql_err)?;

        if require_trusted && !is_workspace_trusted(repo) {
            tx.execute(
                "UPDATE stash_items
                 SET state = 'paused', pause_reason = 'untrusted_workspace'
                 WHERE target_repo = ?1 AND state = 'queued'",
                params![repo_str],
            )
            .map_err(sql_err)?;
            tx.commit().map_err(sql_err)?;
            return Ok(None);
        }

        let session_mode = session_id.map(|s| format!("session:{s}"));
        let candidates: Vec<StashItem> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, sort_order, created_at_ms, source, target_repo, target_mode,
                            target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                            actions_json, state, claimed_by_pid, claimed_at_ms, pause_reason,
                            completed_at_ms, result_summary
                     FROM stash_items
                     WHERE target_repo = ?1 AND state = 'queued'
                     ORDER BY sort_order ASC, id ASC",
                )
                .map_err(sql_err)?;
            let mapped = stmt
                .query_map(params![repo_str], row_to_item)
                .map_err(sql_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sql_err)?;
            mapped
        };

        let mut chosen_id: Option<String> = None;
        for cand in candidates {
            let mode_encoded = cand.target_mode.encode();
            match &cand.target_mode {
                StashTargetMode::NewWorktree => {
                    if !allow_new_worktree {
                        continue;
                    }
                    chosen_id = Some(cand.id);
                    break;
                }
                StashTargetMode::CurrentSession => {
                    if lane_has_blocker(&tx, &repo_str, &mode_encoded, cand.sort_order)? {
                        continue;
                    }
                    chosen_id = Some(cand.id);
                    break;
                }
                StashTargetMode::Session(_) => {
                    if session_mode.as_deref() != Some(mode_encoded.as_str()) {
                        continue;
                    }
                    if lane_has_blocker(&tx, &repo_str, &mode_encoded, cand.sort_order)? {
                        continue;
                    }
                    chosen_id = Some(cand.id);
                    break;
                }
            }
        }

        let Some(id) = chosen_id else {
            tx.commit().map_err(sql_err)?;
            return Ok(None);
        };

        tx.execute(
            "UPDATE stash_items
             SET state = 'claimed', claimed_by_pid = ?2, claimed_at_ms = ?3, pause_reason = NULL
             WHERE id = ?1 AND state = 'queued'",
            params![id, pid, now],
        )
        .map_err(sql_err)?;

        let item = tx
            .query_row(
                "SELECT id, sort_order, created_at_ms, source, target_repo, target_mode,
                        target_worktree, target_harness, spawn_headless, raw_text, cleaned_text,
                        actions_json, state, claimed_by_pid, claimed_at_ms, pause_reason,
                        completed_at_ms, result_summary
                 FROM stash_items WHERE id = ?1",
                params![id],
                row_to_item,
            )
            .optional()
            .map_err(sql_err)?;

        tx.commit().map_err(sql_err)?;
        Ok(item)
    }

    pub fn mark_running(&self, id: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE stash_items SET state = 'running' WHERE id = ?1",
                params![id],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    pub fn mark_done(&self, id: &str, summary: &str) -> Result<()> {
        let now = now_ms();
        self.conn
            .execute(
                "UPDATE stash_items
                 SET state = 'done', completed_at_ms = ?2, result_summary = ?3, pause_reason = NULL
                 WHERE id = ?1",
                params![id, now, summary],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    /// Mark an item failed and optionally pause all subsequent queued items in
    /// the same `(target_repo, target_mode)` session lane so they do not trample
    /// a broken workspace. Independent `new_worktree` items and other repos are
    /// never paused.
    pub fn mark_failed(
        &mut self,
        id: &str,
        reason: &str,
        pause_following_in_lane: bool,
    ) -> Result<usize> {
        let now = now_ms();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sql_err)?;

        let meta: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT target_repo, target_mode, sort_order FROM stash_items WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql_err)?;

        tx.execute(
            "UPDATE stash_items
             SET state = 'failed', completed_at_ms = ?2, result_summary = ?3, pause_reason = ?3
             WHERE id = ?1",
            params![id, now, reason],
        )
        .map_err(sql_err)?;

        let mut paused = 0usize;
        if pause_following_in_lane {
            if let Some((repo, mode, sort_order)) = meta {
                if mode != "new_worktree" {
                    let pause_msg = format!("previous_item_failed:{id}");
                    paused = tx
                        .execute(
                            "UPDATE stash_items
                             SET state = 'paused', pause_reason = ?4
                             WHERE target_repo = ?1 AND target_mode = ?2
                               AND state = 'queued' AND sort_order >= ?3",
                            params![repo, mode, sort_order, pause_msg],
                        )
                        .map_err(sql_err)?;
                }
            }
        }

        tx.commit().map_err(sql_err)?;
        Ok(paused)
    }

    pub fn pause(&self, id: &str, reason: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE stash_items SET state = 'paused', pause_reason = ?2 WHERE id = ?1",
                params![id, reason],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    /// Resume a paused (or failed) item back into `queued`.
    pub fn resume(&self, id: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE stash_items
                 SET state = 'queued', pause_reason = NULL, claimed_by_pid = NULL, claimed_at_ms = NULL
                 WHERE id = ?1 AND state IN ('paused', 'failed')",
                params![id],
            )
            .map_err(sql_err)?;
        Ok(changed > 0)
    }

    /// Resume all paused items for a repo (or globally if `repo` is `None`).
    pub fn resume_all(&self, repo: Option<&Path>) -> Result<usize> {
        let changed = if let Some(repo) = repo {
            let repo_str = canonical_repo_str(repo);
            self.conn
                .execute(
                    "UPDATE stash_items
                     SET state = 'queued', pause_reason = NULL, claimed_by_pid = NULL, claimed_at_ms = NULL
                     WHERE target_repo = ?1 AND state = 'paused'",
                    params![repo_str],
                )
                .map_err(sql_err)?
        } else {
            self.conn
                .execute(
                    "UPDATE stash_items
                     SET state = 'queued', pause_reason = NULL, claimed_by_pid = NULL, claimed_at_ms = NULL
                     WHERE state = 'paused'",
                    [],
                )
                .map_err(sql_err)?
        };
        Ok(changed)
    }

    pub fn cancel(&self, id: &str) -> Result<bool> {
        let now = now_ms();
        let changed = self
            .conn
            .execute(
                "UPDATE stash_items
                 SET state = 'canceled', completed_at_ms = ?2
                 WHERE id = ?1 AND state IN ('queued', 'paused')",
                params![id, now],
            )
            .map_err(sql_err)?;
        Ok(changed > 0)
    }

    /// Move an item ahead of all other queued items.
    pub fn promote(&self, id: &str) -> Result<bool> {
        let min_order: Option<i64> = self
            .conn
            .query_row(
                "SELECT MIN(sort_order) FROM stash_items WHERE state IN ('queued', 'paused')",
                [],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let new_order = min_order.unwrap_or_else(now_ms).saturating_sub(1);
        let changed = self
            .conn
            .execute(
                "UPDATE stash_items SET sort_order = ?2 WHERE id = ?1 AND state IN ('queued', 'paused')",
                params![id, new_order],
            )
            .map_err(sql_err)?;
        Ok(changed > 0)
    }

    /// Reap claims held by dead processes so crashed runs never strand queued work.
    pub fn reap_stale_claims(&self) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, claimed_by_pid FROM stash_items
                 WHERE state IN ('claimed', 'running')",
            )
            .map_err(sql_err)?;
        let claimed: Vec<(String, Option<i64>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(sql_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        drop(stmt);

        let mut reaped = 0usize;
        for (id, pid_opt) in claimed {
            let alive = pid_opt
                .and_then(|p| u32::try_from(p).ok())
                .is_some_and(pid_is_alive);
            if !alive {
                let changed = self
                    .conn
                    .execute(
                        "UPDATE stash_items
                         SET state = 'queued', claimed_by_pid = NULL, claimed_at_ms = NULL,
                             pause_reason = 'reaped_stale_claim'
                         WHERE id = ?1 AND state IN ('claimed', 'running')",
                        params![id],
                    )
                    .map_err(sql_err)?;
                reaped += changed;
            }
        }
        Ok(reaped)
    }

    /// Return distinct target repositories ordered by most recent stash activity,
    /// merged with any trusted workspaces.
    pub fn recent_repos(&self, limit: usize) -> Result<Vec<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT target_repo, MAX(created_at_ms) AS last_seen
                 FROM stash_items
                 GROUP BY target_repo
                 ORDER BY last_seen DESC
                 LIMIT ?1",
            )
            .map_err(sql_err)?;
        let mut repos: Vec<PathBuf> = stmt
            .query_map(params![limit as i64], |r| {
                let s: String = r.get(0)?;
                Ok(PathBuf::from(s))
            })
            .map_err(sql_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sql_err)?;

        for trusted in crate::trust::trusted_workspaces() {
            if repos.len() >= limit {
                break;
            }
            if !repos.contains(&trusted) {
                repos.push(trusted);
            }
        }
        Ok(repos)
    }
}

fn lane_has_blocker(
    tx: &rusqlite::Transaction<'_>,
    repo: &str,
    mode: &str,
    sort_order: i64,
) -> Result<bool> {
    let count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM stash_items
             WHERE target_repo = ?1 AND target_mode = ?2
               AND (state IN ('claimed', 'running')
                    OR (state = 'paused' AND sort_order <= ?3))",
            params![repo, mode, sort_order],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    Ok(count > 0)
}

fn row_to_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<StashItem> {
    let source_raw: String = row.get(3)?;
    let repo_raw: String = row.get(4)?;
    let mode_raw: String = row.get(5)?;
    let spawn_headless: i64 = row.get(8)?;
    let actions_raw: String = row.get(11)?;
    let state_raw: String = row.get(12)?;
    let claimed_pid: Option<i64> = row.get(13)?;

    let actions = serde_json::from_str::<Vec<StashAction>>(&actions_raw).unwrap_or_default();

    Ok(StashItem {
        id: row.get(0)?,
        sort_order: row.get(1)?,
        created_at_ms: row.get(2)?,
        source: StashSource::parse(&source_raw),
        target_repo: PathBuf::from(repo_raw),
        target_mode: StashTargetMode::decode(&mode_raw),
        target_worktree: row.get(6)?,
        target_harness: row.get(7)?,
        spawn_headless: spawn_headless != 0,
        raw_text: row.get(9)?,
        cleaned_text: row.get(10)?,
        actions,
        state: StashState::parse(&state_raw),
        claimed_by_pid: claimed_pid.and_then(|p| u32::try_from(p).ok()),
        claimed_at_ms: row.get(14)?,
        pause_reason: row.get(15)?,
        completed_at_ms: row.get(16)?,
        result_summary: row.get(17)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> (StashStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-stash-test-{}-{}-{}",
            name,
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("stash.db");
        let store = StashStore::open(&db_path).expect("open stash store");
        (store, dir)
    }

    #[test]
    fn fifo_enqueue_claim_and_complete() {
        let (mut store, dir) = temp_store("fifo");
        let repo = dir.join("repo-a");
        std::fs::create_dir_all(&repo).unwrap();

        let a = store.enqueue(StashDraft::simple(&repo, "first")).unwrap();
        let b = store.enqueue(StashDraft::simple(&repo, "second")).unwrap();
        assert_eq!(store.count_pending(Some(&repo)).unwrap(), 2);

        let c1 = store
            .claim_next(&repo, None, true, false)
            .unwrap()
            .expect("claim first");
        assert_eq!(c1.id, a.id);
        assert_eq!(c1.state, StashState::Claimed);

        // While first is claimed in current_session, second must not be claimed.
        assert!(store
            .claim_next(&repo, None, true, false)
            .unwrap()
            .is_none());

        store.mark_running(&c1.id).unwrap();
        store.mark_done(&c1.id, "tests green").unwrap();

        let c2 = store
            .claim_next(&repo, None, true, false)
            .unwrap()
            .expect("claim second");
        assert_eq!(c2.id, b.id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failure_pauses_same_session_lane_but_leaves_new_worktree_and_other_repos_runnable() {
        let (mut store, dir) = temp_store("pause-lane");
        let repo_a = dir.join("repo-a");
        let repo_b = dir.join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        let a1 = store
            .enqueue(StashDraft::simple(&repo_a, "step 1"))
            .unwrap();
        let a2 = store
            .enqueue(StashDraft::simple(&repo_a, "step 2"))
            .unwrap();
        let mut wt_draft = StashDraft::simple(&repo_a, "independent worktree");
        wt_draft.target_mode = StashTargetMode::NewWorktree;
        wt_draft.target_worktree = Some("feat-x".into());
        let a_wt = store.enqueue(wt_draft).unwrap();
        let b1 = store
            .enqueue(StashDraft::simple(&repo_b, "other repo"))
            .unwrap();

        let c1 = store
            .claim_next(&repo_a, None, false, false)
            .unwrap()
            .unwrap();
        assert_eq!(c1.id, a1.id);

        let paused_count = store.mark_failed(&a1.id, "gate_failed", true).unwrap();
        assert_eq!(paused_count, 1);

        // a2 is now paused and cannot be claimed until resumed.
        assert_eq!(
            store.get(&a2.id).unwrap().unwrap().state,
            StashState::Paused
        );
        assert!(store
            .claim_next(&repo_a, None, false, false)
            .unwrap()
            .is_none());

        // Independent new_worktree lane in repo_a is still runnable.
        let c_wt = store
            .claim_next(&repo_a, None, true, false)
            .unwrap()
            .unwrap();
        assert_eq!(c_wt.id, a_wt.id);

        // Other repo is still runnable.
        let c_b = store
            .claim_next(&repo_b, None, true, false)
            .unwrap()
            .unwrap();
        assert_eq!(c_b.id, b1.id);

        // Resuming a2 lets it drain.
        assert!(store.resume(&a2.id).unwrap());
        let c2 = store
            .claim_next(&repo_a, None, false, false)
            .unwrap()
            .unwrap();
        assert_eq!(c2.id, a2.id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn promote_moves_item_to_front_and_reaper_recovers_dead_pid() {
        let (mut store, dir) = temp_store("promote-reap");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let first = store.enqueue(StashDraft::simple(&repo, "first")).unwrap();
        let second = store.enqueue(StashDraft::simple(&repo, "urgent")).unwrap();
        assert!(store.promote(&second.id).unwrap());

        let claimed = store.claim_next(&repo, None, true, false).unwrap().unwrap();
        assert_eq!(claimed.id, second.id);

        // Simulate a dead PID holding the claim.
        store
            .conn
            .execute(
                "UPDATE stash_items SET claimed_by_pid = 999999 WHERE id = ?1",
                params![second.id],
            )
            .unwrap();
        let reaped = store.reap_stale_claims().unwrap();
        assert_eq!(reaped, 1);
        assert_eq!(
            store.get(&second.id).unwrap().unwrap().state,
            StashState::Queued
        );
        assert!(store.cancel(&first.id).unwrap());
        assert_eq!(
            store.get(&first.id).unwrap().unwrap().state,
            StashState::Canceled
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
