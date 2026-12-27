//! Terminal-native Git safety: per-turn lightweight checkpoints, `/undo`,
//! `/diff`, and isolated `/worktree` workspaces.
//!
//! Checkpoints use a temporary `GIT_INDEX_FILE` plus `git write-tree` and
//! `git commit-tree` pinned under `refs/morpheus/checkpoints/<tab>/<id>`.
//! That captures tracked edits, deletions, and untracked non-ignored files
//! without touching `HEAD`, `.git/index`, `git stash`, or `.gitignore`'d
//! build directories.

use crate::error::{Result, RuntimeError};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Cap unified diff output returned to the TUI so huge generated diffs never stall rendering.
pub const MAX_DIFF_BYTES: usize = 128 * 1024;

static TEMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempIndexGuard(PathBuf);

impl TempIndexGuard {
    fn new() -> Self {
        let seq = TEMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "morpheus-git-idx-{}-{}-{seq}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// One persisted Morpheus turn checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCheckpoint {
    pub id: String,
    pub ref_name: String,
    pub commit_oid: String,
    pub tree_oid: String,
    pub label: String,
    pub created_at_unix_s: u64,
}

/// Outcome of restoring a checkpoint via `/undo`.
#[derive(Debug, Clone)]
pub struct RestoreOutcome {
    pub restored: GitCheckpoint,
    pub safety_checkpoint: Option<GitCheckpoint>,
    pub files_removed: usize,
}

/// Which diff view to produce for `/diff`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffMode {
    WorkingTree,
    Staged,
    Stat,
    Checkpoint(Option<String>),
    /// Net change of one completed turn: the pre-turn checkpoint vs the
    /// `after …` checkpoint for the same prompt. `1` is the newest turn.
    Turn(Option<String>),
    Ref(String),
}

/// Output of a `/diff` query.
#[derive(Debug, Clone)]
pub struct DiffReport {
    pub title: String,
    pub body: String,
    pub truncated: bool,
    pub empty: bool,
}

/// One Git worktree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub is_main: bool,
}

fn sanitize_ref_segment(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    cmd
}

fn run_git_text(mut cmd: Command, context: &str) -> Result<String> {
    let output = cmd
        .output()
        .map_err(|err| RuntimeError::Adapter(format!("{context}: failed to run git: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(RuntimeError::Adapter(format!(
            "{context}: {}",
            if stderr.is_empty() {
                format!("git exited with {}", output.status)
            } else {
                stderr
            }
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Return the canonical top-level Git repository root if `dir` is inside a worktree.
pub fn git_repo_root(dir: &Path) -> Option<PathBuf> {
    let output = git_cmd(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

/// Return the current Git branch name (or short HEAD SHA if detached).
pub fn git_branch_label(dir: &Path) -> Option<String> {
    if let Some(fast) = read_git_head_fast(dir) {
        return Some(fast.branch);
    }
    let output = git_cmd(dir)
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .ok()?;
    if output.status.success() {
        let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !branch.is_empty() {
            return Some(branch);
        }
    }
    let head = git_cmd(dir)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if head.status.success() {
        let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
        if !sha.is_empty() {
            return Some(sha);
        }
    }
    None
}

/// Zero-subprocess Git `HEAD` and linked-worktree metadata read directly from
/// `.git/HEAD` (or a `.git` worktree pointer file). Safe for hot startup paths
/// because it never spawns `git` and bounds file reads to <= 1 KiB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHeadFast {
    pub branch: String,
    pub is_linked_worktree: bool,
}

/// Lightweight working-tree dirty summary computed off-thread after turns or
/// Git mutations (never on the render thread or cold-start frame).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitDirtySummary {
    pub changed_files: usize,
    pub added: usize,
    pub deleted: usize,
}

impl GitDirtySummary {
    pub fn is_dirty(&self) -> bool {
        self.changed_files > 0 || self.added > 0 || self.deleted > 0
    }

    pub fn compact_badge(&self) -> Option<String> {
        if !self.is_dirty() {
            return None;
        }
        if self.added > 0 || self.deleted > 0 {
            Some(format!("+{}/-{}", self.added, self.deleted))
        } else {
            Some(format!("{} dirty", self.changed_files))
        }
    }
}

fn read_bounded_utf8(path: &Path, cap: usize) -> Option<String> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > cap as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(cap.min(512));
    file.take((cap as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > cap {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn parse_head_ref_content(raw: &str) -> Option<String> {
    let line = raw.lines().next()?.trim();
    if line.is_empty() || line.chars().any(char::is_control) {
        return None;
    }
    if let Some(rest) = line.strip_prefix("ref:") {
        let target = rest.trim();
        let short = target
            .strip_prefix("refs/heads/")
            .or_else(|| target.strip_prefix("refs/"))
            .unwrap_or(target);
        if short.is_empty() || short.chars().any(char::is_control) {
            None
        } else {
            Some(short.to_string())
        }
    } else if line.len() >= 7 && line.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(line[..7.min(line.len())].to_string())
    } else {
        None
    }
}

/// Read the active Git branch (or short detached OID) and linked-worktree flag
/// in pure Rust without spawning a child process.
pub fn read_git_head_fast(dir: &Path) -> Option<GitHeadFast> {
    for ancestor in dir.ancestors().take(64) {
        let dot_git = ancestor.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return None;
        }
        if meta.file_type().is_dir() {
            let head_raw = read_bounded_utf8(&dot_git.join("HEAD"), 512)?;
            let branch = parse_head_ref_content(&head_raw)?;
            return Some(GitHeadFast {
                branch,
                is_linked_worktree: false,
            });
        }
        if meta.file_type().is_file() {
            let ptr_raw = read_bounded_utf8(&dot_git, 1024)?;
            let first = ptr_raw.lines().next()?.trim();
            let gitdir_raw = first.strip_prefix("gitdir:")?.trim();
            if gitdir_raw.is_empty() || gitdir_raw.chars().any(char::is_control) {
                return None;
            }
            let gitdir = {
                let p = Path::new(gitdir_raw);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    ancestor.join(p)
                }
            };
            let gitdir_meta = std::fs::symlink_metadata(&gitdir).ok()?;
            if !gitdir_meta.file_type().is_dir() {
                return None;
            }
            let head_raw = read_bounded_utf8(&gitdir.join("HEAD"), 512)?;
            let branch = parse_head_ref_content(&head_raw)?;
            let is_linked_worktree = std::fs::symlink_metadata(gitdir.join("commondir"))
                .ok()
                .is_some_and(|m| m.file_type().is_file());
            return Some(GitHeadFast {
                branch,
                is_linked_worktree,
            });
        }
        return None;
    }
    None
}

/// Compute changed file count and line additions/deletions off-thread.
pub fn summarize_git_dirty(dir: &Path) -> Option<GitDirtySummary> {
    let root = git_repo_root(dir)?;
    let status = git_cmd(&root)
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=normal"])
        .output()
        .ok()?;
    if !status.status.success() {
        return None;
    }
    let mut changed_files = 0usize;
    let mut tokens = status.stdout.split(|b| *b == 0);
    while let Some(entry) = tokens.next() {
        if entry.len() < 3 {
            continue;
        }
        changed_files += 1;
        let x = entry[0];
        let y = entry[1];
        if x == b'R' || x == b'C' || y == b'R' || y == b'C' {
            let _ = tokens.next();
        }
    }
    if changed_files == 0 {
        return Some(GitDirtySummary::default());
    }

    let mut added = 0usize;
    let mut deleted = 0usize;
    let accumulate_numstat = |bytes: &[u8], add: &mut usize, del: &mut usize| {
        let text = String::from_utf8_lossy(bytes);
        let mut parts = text.split('\0');
        while let Some(rec) = parts.next() {
            if rec.is_empty() {
                continue;
            }
            let mut cols = rec.splitn(3, '\t');
            let a = cols.next().unwrap_or("");
            let d = cols.next().unwrap_or("");
            let path_part = cols.next().unwrap_or("");
            if let Ok(n) = a.parse::<usize>() {
                *add = add.saturating_add(n);
            }
            if let Ok(n) = d.parse::<usize>() {
                *del = del.saturating_add(n);
            }
            // In `-z` mode, renames emit empty path_part followed by two NUL-terminated paths.
            if path_part.is_empty() {
                let _ = parts.next();
                let _ = parts.next();
            }
        }
    };

    if has_head_commit(&root) {
        if let Ok(diff_out) = git_cmd(&root)
            .args(["diff", "HEAD", "--numstat", "-z"])
            .output()
        {
            if diff_out.status.success() {
                accumulate_numstat(&diff_out.stdout, &mut added, &mut deleted);
            }
        }
    } else {
        for extra in [
            &["diff", "--numstat", "-z"][..],
            &["diff", "--cached", "--numstat", "-z"][..],
        ] {
            if let Ok(diff_out) = git_cmd(&root).args(extra).output() {
                if diff_out.status.success() {
                    accumulate_numstat(&diff_out.stdout, &mut added, &mut deleted);
                }
            }
        }
    }

    Some(GitDirtySummary {
        changed_files,
        added,
        deleted,
    })
}

fn has_head_commit(root: &Path) -> bool {
    git_cmd(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Return true only when `dir` is inside a Git repository with a valid `HEAD`
/// commit (false for non-git directories and unborn repositories).
pub fn has_git_head(dir: &Path) -> bool {
    git_repo_root(dir).is_some_and(|root| has_head_commit(&root))
}

/// Snapshot the entire non-ignored working tree into a Git tree object using a
/// temporary `GIT_INDEX_FILE`, leaving the user's real `.git/index` untouched.
/// Maximum size of a single untracked file included in an automatic checkpoint
/// (4 MiB). Prevents hashing gigabytes of untracked ML models, videos, or
/// build artifacts on every turn.
const MAX_CHECKPOINT_UNTRACKED_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum total untracked bytes included in an automatic checkpoint (32 MiB).
const MAX_CHECKPOINT_UNTRACKED_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum number of untracked files staged into an automatic checkpoint.
const MAX_CHECKPOINT_UNTRACKED_FILES: usize = 1_000;

struct WorkingTreeSnapshot {
    tree_oid: String,
    excluded_untracked: HashSet<String>,
}

fn snapshot_working_tree(root: &Path) -> Result<String> {
    Ok(snapshot_working_tree_detailed(root)?.tree_oid)
}

fn snapshot_working_tree_detailed(root: &Path) -> Result<WorkingTreeSnapshot> {
    let tmp_idx = TempIndexGuard::new();
    if has_head_commit(root) {
        let mut read_tree = git_cmd(root);
        read_tree
            .env("GIT_INDEX_FILE", tmp_idx.path())
            .args(["read-tree", "HEAD"]);
        let _ = run_git_text(read_tree, "git read-tree HEAD")?;

        // 1. Always stage modifications/deletions to tracked files (fast).
        let mut add_tracked = git_cmd(root);
        add_tracked
            .env("GIT_INDEX_FILE", tmp_idx.path())
            .args(["add", "-u"]);
        let _ = run_git_text(add_tracked, "git add -u (temp index)")?;
    }

    // 2. Stage bounded, small untracked source files only so huge untracked
    //    directories (ML weights, videos, datasets) never stall dispatch or
    //    bloat `.git/objects`. Track every excluded untracked path so restore
    //    and worktree integration never delete or silently overwrite them.
    let mut excluded_untracked: HashSet<String> = HashSet::new();
    let mut ls = git_cmd(root);
    ls.env("GIT_INDEX_FILE", tmp_idx.path()).args([
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
    ]);
    let ls_out = ls
        .output()
        .map_err(|e| RuntimeError::Adapter(format!("git ls-files failed: {e}")))?;
    if ls_out.status.success() && !ls_out.stdout.is_empty() {
        let mut staged_paths: Vec<&[u8]> = Vec::new();
        let mut total_bytes: u64 = 0;
        for rel_bytes in ls_out.stdout.split(|&b| b == 0) {
            if rel_bytes.is_empty() {
                continue;
            }
            let Ok(rel_str) = std::str::from_utf8(rel_bytes) else {
                excluded_untracked.insert(String::from_utf8_lossy(rel_bytes).into_owned());
                continue;
            };
            let full_path = root.join(rel_str);
            let Ok(meta) = std::fs::symlink_metadata(&full_path) else {
                continue;
            };
            if meta.is_dir() {
                continue;
            }
            if staged_paths.len() >= MAX_CHECKPOINT_UNTRACKED_FILES {
                excluded_untracked.insert(rel_str.to_string());
                continue;
            }
            let size = meta.len();
            if size > MAX_CHECKPOINT_UNTRACKED_FILE_BYTES {
                excluded_untracked.insert(rel_str.to_string());
                continue;
            }
            if total_bytes.saturating_add(size) > MAX_CHECKPOINT_UNTRACKED_TOTAL_BYTES {
                excluded_untracked.insert(rel_str.to_string());
                continue;
            }
            total_bytes = total_bytes.saturating_add(size);
            staged_paths.push(rel_bytes);
        }

        if !staged_paths.is_empty() {
            let mut add_untracked = git_cmd(root);
            add_untracked
                .env("GIT_INDEX_FILE", tmp_idx.path())
                .args(["add", "--pathspec-from-file=-", "--pathspec-file-nul"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = add_untracked.spawn().map_err(|e| {
                RuntimeError::Adapter(format!("git add untracked spawn failed: {e}"))
            })?;
            if let Some(mut stdin) = child.stdin.take() {
                for p in staged_paths {
                    let _ = stdin.write_all(p);
                    let _ = stdin.write_all(&[0]);
                }
            }
            let out = child.wait_with_output().map_err(|e| {
                RuntimeError::Adapter(format!("git add untracked wait failed: {e}"))
            })?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(RuntimeError::Adapter(format!(
                    "git add untracked (temp index) failed: {}",
                    stderr.trim()
                )));
            }
        }
    }

    let mut write_tree = git_cmd(root);
    write_tree
        .env("GIT_INDEX_FILE", tmp_idx.path())
        .arg("write-tree");
    let tree_oid = run_git_text(write_tree, "git write-tree")?
        .trim()
        .to_string();
    if tree_oid.is_empty() {
        return Err(RuntimeError::Adapter(
            "git write-tree returned empty oid".into(),
        ));
    }
    Ok(WorkingTreeSnapshot {
        tree_oid,
        excluded_untracked,
    })
}

/// Normalise a checkpoint label exactly as [`create_checkpoint`] stores it:
/// first line, trimmed, capped at 72 chars, with an empty label falling back to
/// the generic message. Callers that map checkpoints back to prompts must use
/// this rather than re-implementing the transformation.
pub fn checkpoint_label(raw: &str) -> String {
    let clean: String = raw
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(72)
        .collect();
    if clean.is_empty() {
        "morpheus checkpoint".to_string()
    } else {
        clean
    }
}

/// Create and pin a lightweight Git checkpoint for `tab`.
pub fn create_checkpoint(dir: &Path, tab: &str, label: &str) -> Result<GitCheckpoint> {
    let root = git_repo_root(dir)
        .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;
    let tree_oid = snapshot_working_tree(&root)?;
    let message = checkpoint_label(label);

    let mut commit_tree = git_cmd(&root);
    commit_tree
        .env("GIT_AUTHOR_NAME", "Morpheus")
        .env("GIT_AUTHOR_EMAIL", "morpheus@local")
        .env("GIT_COMMITTER_NAME", "Morpheus")
        .env("GIT_COMMITTER_EMAIL", "morpheus@local")
        .args(["commit-tree", &tree_oid, "-m", &message]);
    let commit_oid = run_git_text(commit_tree, "git commit-tree")?
        .trim()
        .to_string();

    let now_ms = crate::now_unix_ms();
    let seq = TEMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let tab_seg = sanitize_ref_segment(tab, "main");
    let id = format!("{now_ms:013}-{seq:04}");
    let ref_name = format!("refs/morpheus/checkpoints/{tab_seg}/{id}");

    let mut update_ref = git_cmd(&root);
    update_ref.args(["update-ref", &ref_name, &commit_oid]);
    let _ = run_git_text(update_ref, "git update-ref")?;

    Ok(GitCheckpoint {
        id,
        ref_name,
        commit_oid,
        tree_oid,
        label: message,
        created_at_unix_s: now_ms / 1000,
    })
}

/// List checkpoints for `tab`, newest first.
pub fn list_checkpoints(dir: &Path, tab: &str) -> Result<Vec<GitCheckpoint>> {
    let root = git_repo_root(dir)
        .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;
    let tab_seg = sanitize_ref_segment(tab, "main");
    let prefix = format!("refs/morpheus/checkpoints/{tab_seg}");

    let mut cmd = git_cmd(&root);
    cmd.args([
        "for-each-ref",
        "--sort=-refname",
        "--format=%(refname)\t%(objectname)\t%(tree)\t%(committerdate:unix)\t%(subject)",
        &prefix,
    ]);
    let text = run_git_text(cmd, "git for-each-ref")?;
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(5, '\t');
        let Some(ref_name) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(commit_oid) = parts.next() else {
            continue;
        };
        let Some(tree_oid) = parts.next() else {
            continue;
        };
        let created_at_unix_s = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let label = parts.next().unwrap_or("").to_string();
        let id = ref_name.rsplit('/').next().unwrap_or(ref_name).to_string();
        out.push(GitCheckpoint {
            id,
            ref_name: ref_name.to_string(),
            commit_oid: commit_oid.to_string(),
            tree_oid: tree_oid.to_string(),
            label,
            created_at_unix_s,
        });
    }
    Ok(out)
}

/// Atomically move `refs/morpheus/checkpoints/<old_seg>/*` to
/// `refs/morpheus/checkpoints/<new_seg>/*` via `git update-ref --stdin`.
///
/// Returns `Ok(0)` outside a Git repository, when `old_seg == new_seg`, or when
/// `old_tab` has no checkpoints. Refuses without mutating any refs if a target
/// checkpoint ref already exists under `new_seg`.
pub fn rename_checkpoints(dir: &Path, old_tab: &str, new_tab: &str) -> Result<usize> {
    let Some(root) = git_repo_root(dir) else {
        return Ok(0);
    };
    let old_seg = sanitize_ref_segment(old_tab, "main");
    let new_seg = sanitize_ref_segment(new_tab, "main");
    if old_seg == new_seg {
        return Ok(0);
    }

    let old_base = format!("refs/morpheus/checkpoints/{old_seg}");
    let old_prefix = format!("{old_base}/");
    let new_base = format!("refs/morpheus/checkpoints/{new_seg}");
    let new_prefix = format!("{new_base}/");

    let mut list_old = git_cmd(&root);
    list_old.args([
        "for-each-ref",
        "--format=%(refname)\t%(objectname)",
        &old_base,
    ]);
    let old_text = run_git_text(list_old, "git for-each-ref (old checkpoints)")?;
    let mut moves: Vec<(String, String, String)> = Vec::new();
    for line in old_text.lines() {
        let Some((ref_name, oid)) = line.split_once('\t') else {
            continue;
        };
        let Some(suffix) = ref_name.strip_prefix(&old_prefix) else {
            continue;
        };
        if suffix.is_empty() || oid.trim().is_empty() {
            continue;
        }
        moves.push((
            ref_name.to_string(),
            format!("{new_prefix}{suffix}"),
            oid.trim().to_string(),
        ));
    }
    if moves.is_empty() {
        return Ok(0);
    }

    let mut list_new = git_cmd(&root);
    list_new.args(["for-each-ref", "--format=%(refname)", &new_base]);
    let existing_new = run_git_text(list_new, "git for-each-ref (target checkpoints)")?;
    if existing_new
        .lines()
        .map(str::trim)
        .any(|line| line == new_base || line.starts_with(&new_prefix))
    {
        return Err(RuntimeError::Adapter(format!(
            "target checkpoint refs already exist under {new_base}"
        )));
    }

    let mut update = git_cmd(&root);
    update
        .args(["update-ref", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = update
        .spawn()
        .map_err(|err| RuntimeError::Adapter(format!("git update-ref --stdin spawn: {err}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        for (old_ref, new_ref, oid) in &moves {
            writeln!(stdin, "create {new_ref} {oid}").map_err(|err| {
                RuntimeError::Adapter(format!("git update-ref --stdin write: {err}"))
            })?;
            writeln!(stdin, "delete {old_ref} {oid}").map_err(|err| {
                RuntimeError::Adapter(format!("git update-ref --stdin write: {err}"))
            })?;
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|err| RuntimeError::Adapter(format!("git update-ref --stdin wait: {err}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RuntimeError::Adapter(format!(
            "git update-ref --stdin failed: {}",
            if stderr.is_empty() {
                format!("git exited with {}", out.status)
            } else {
                stderr
            }
        )));
    }
    Ok(moves.len())
}

fn find_checkpoint(checkpoints: &[GitCheckpoint], target: Option<&str>) -> Option<GitCheckpoint> {
    let Some(query) = target.map(str::trim).filter(|s| !s.is_empty()) else {
        return checkpoints.first().cloned();
    };
    if let Ok(index) = query.parse::<usize>() {
        if index >= 1 && index <= checkpoints.len() {
            return Some(checkpoints[index - 1].clone());
        }
    }
    checkpoints
        .iter()
        .find(|cp| {
            cp.id == query
                || cp.id.starts_with(query)
                || cp.commit_oid.starts_with(query)
                || cp.tree_oid.starts_with(query)
        })
        .cloned()
}

fn list_tree_paths(root: &Path, tree_oid: &str) -> Result<HashSet<String>> {
    let output = git_cmd(root)
        .args(["ls-tree", "-r", "-z", "--name-only", tree_oid])
        .output()
        .map_err(|err| RuntimeError::Adapter(format!("git ls-tree: {err}")))?;
    if !output.status.success() {
        return Err(RuntimeError::Adapter(format!(
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect())
}

fn list_working_non_ignored_paths(root: &Path) -> Result<Vec<String>> {
    let output = git_cmd(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .map_err(|err| RuntimeError::Adapter(format!("git ls-files: {err}")))?;
    if !output.status.success() {
        return Err(RuntimeError::Adapter(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect())
}

fn working_file_matches_tree_entry(root: &Path, tree_oid: &str, rel: &str) -> Result<bool> {
    let full = root.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return Ok(false);
    };
    if meta.is_dir() {
        return Ok(false);
    }
    let ls = git_cmd(root)
        .args(["ls-tree", "-l", tree_oid, "--", rel])
        .output()
        .map_err(|err| RuntimeError::Adapter(format!("git ls-tree: {err}")))?;
    if !ls.status.success() {
        return Ok(false);
    }
    let line = String::from_utf8_lossy(&ls.stdout);
    let Some(first_line) = line.lines().next() else {
        return Ok(false);
    };
    let Some((header, _)) = first_line.split_once('\t') else {
        return Ok(false);
    };
    let mut cols = header.split_ascii_whitespace();
    let (Some(mode), Some(kind), Some(tree_blob_oid), Some(size_str)) =
        (cols.next(), cols.next(), cols.next(), cols.next())
    else {
        return Ok(false);
    };
    if kind != "blob" {
        return Ok(false);
    }
    let is_symlink = meta.file_type().is_symlink();
    if is_symlink != (mode == "120000") {
        return Ok(false);
    }
    if !is_symlink {
        let Ok(expected_size) = size_str.parse::<u64>() else {
            return Ok(false);
        };
        if meta.len() != expected_size {
            return Ok(false);
        }
    }
    let hash_out = if is_symlink {
        let target = std::fs::read_link(&full)?;
        let mut child = git_cmd(root)
            .args(["hash-object", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| RuntimeError::Adapter(format!("git hash-object spawn: {err}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                let _ = stdin.write_all(target.as_os_str().as_bytes());
            }
            #[cfg(not(unix))]
            {
                let _ = stdin.write_all(target.to_string_lossy().as_bytes());
            }
        }
        child
            .wait_with_output()
            .map_err(|err| RuntimeError::Adapter(format!("git hash-object wait: {err}")))?
    } else {
        git_cmd(root)
            .arg("hash-object")
            .arg("--")
            .arg(&full)
            .output()
            .map_err(|err| RuntimeError::Adapter(format!("git hash-object: {err}")))?
    };
    if !hash_out.status.success() {
        return Ok(false);
    }
    let disk_oid = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();
    Ok(disk_oid == tree_blob_oid)
}

/// Restore the working tree to a prior checkpoint without mutating `HEAD` or
/// `.git/index`. Saves a `pre-undo` safety checkpoint first when the working
/// tree differs from the target so `/undo` itself is reversible.
pub fn restore_checkpoint(dir: &Path, tab: &str, target: Option<&str>) -> Result<RestoreOutcome> {
    let root = git_repo_root(dir)
        .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;
    let checkpoints = list_checkpoints(&root, tab)?;
    let chosen = find_checkpoint(&checkpoints, target).ok_or_else(|| {
        RuntimeError::Adapter(match target {
            Some(q) => format!("no checkpoint matching {q:?}; run `/undo list` to inspect"),
            None => "no checkpoints recorded for this tab yet".into(),
        })
    })?;

    let current_snapshot = snapshot_working_tree_detailed(&root)?;
    let target_paths = list_tree_paths(&root, &chosen.tree_oid)?;
    let current_paths = list_working_non_ignored_paths(&root)?;

    // Never remove untracked files that were excluded from checkpoint snapshots
    // (exceeding per-file size, total byte, or file-count caps).
    let mut to_remove = Vec::new();
    for rel in current_paths {
        if !target_paths.contains(&rel) && !current_snapshot.excluded_untracked.contains(&rel) {
            to_remove.push(rel);
        }
    }

    // Refuse before mutating anything if restoring `target_paths` or removing
    // `to_remove` would overwrite or collide with an excluded untracked file.
    let mut unchanged_excluded_targets: HashSet<String> = HashSet::new();
    if !current_snapshot.excluded_untracked.is_empty() {
        for rel in &to_remove {
            for excluded in &current_snapshot.excluded_untracked {
                if is_strict_ancestor(rel, excluded) || is_strict_ancestor(excluded, rel) {
                    return Err(RuntimeError::Integrity(format!(
                        "refusing to remove path {rel:?} colliding with unsnapshotted untracked file {excluded:?}"
                    )));
                }
            }
        }
        for rel in &target_paths {
            for excluded in &current_snapshot.excluded_untracked {
                if rel == excluded {
                    if working_file_matches_tree_entry(&root, &chosen.tree_oid, rel)? {
                        unchanged_excluded_targets.insert(rel.clone());
                    } else {
                        return Err(RuntimeError::Integrity(format!(
                            "refusing to overwrite unsnapshotted untracked file {rel:?} during checkpoint restore"
                        )));
                    }
                } else if is_strict_ancestor(rel, excluded) || is_strict_ancestor(excluded, rel) {
                    return Err(RuntimeError::Integrity(format!(
                        "refusing to overwrite path {rel:?} colliding with unsnapshotted untracked file {excluded:?}"
                    )));
                }
            }
        }
    }

    // Validate all ancestor symlinks before mutating the working tree or
    // creating a safety checkpoint.
    let to_remove_set: HashSet<String> = to_remove.iter().cloned().collect();
    for rel in &to_remove {
        let _ = check_repo_ancestors_no_symlinks(&root, rel, "removing")?;
    }
    for rel in &target_paths {
        let _ =
            check_repo_ancestors_no_symlinks_allowing(&root, rel, "checking out", &to_remove_set)?;
    }

    let safety_checkpoint = if current_snapshot.tree_oid != chosen.tree_oid {
        Some(create_checkpoint(
            &root,
            tab,
            &format!(
                "pre-undo before {}",
                &chosen.commit_oid[..8.min(chosen.commit_oid.len())]
            ),
        )?)
    } else {
        None
    };

    let mut files_removed = 0usize;
    for rel in &to_remove {
        if check_repo_ancestors_no_symlinks(&root, rel, "removing")? != AncestorWalk::AllDirs {
            continue;
        }
        let full = root.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if (meta.is_file() || meta.file_type().is_symlink()) && std::fs::remove_file(&full).is_ok()
        {
            files_removed += 1;
            // Prune newly empty parent directories without leaving `root`.
            let mut parent = full.parent();
            while let Some(dir_path) = parent {
                if dir_path == root {
                    break;
                }
                if std::fs::remove_dir(dir_path).is_err() {
                    break;
                }
                parent = dir_path.parent();
            }
        }
    }

    if !target_paths.is_empty() {
        if unchanged_excluded_targets.is_empty() {
            for rel in &target_paths {
                let _ = check_repo_ancestors_no_symlinks(&root, rel, "checking out")?;
            }
            let tmp_idx = TempIndexGuard::new();
            let mut read_tree = git_cmd(&root);
            read_tree
                .env("GIT_INDEX_FILE", tmp_idx.path())
                .args(["read-tree", &chosen.tree_oid]);
            let _ = run_git_text(read_tree, "git read-tree (restore)")?;

            let mut checkout = git_cmd(&root);
            checkout
                .env("GIT_INDEX_FILE", tmp_idx.path())
                .args(["checkout-index", "-a", "-f"]);
            let _ = run_git_text(checkout, "git checkout-index")?;
        } else {
            let paths_to_checkout: Vec<String> = target_paths
                .iter()
                .filter(|rel| !unchanged_excluded_targets.contains(*rel))
                .cloned()
                .collect();
            checkout_paths_from_tree(&root, &chosen.tree_oid, &paths_to_checkout)?;
        }
    }

    Ok(RestoreOutcome {
        restored: chosen,
        safety_checkpoint,
        files_removed,
    })
}

fn cap_diff_body(mut body: String) -> (String, bool) {
    if body.len() <= MAX_DIFF_BYTES {
        return (body, false);
    }
    let mut cut = MAX_DIFF_BYTES;
    while cut > 0 && !body.is_char_boundary(cut) {
        cut -= 1;
    }
    body.truncate(cut);
    body.push_str("\n\n... [diff truncated at 128 KiB; run `!git diff` for full output]");
    (body, true)
}

/// Compute a clean diff report for `/diff`.
pub fn git_diff(dir: &Path, tab: &str, mode: DiffMode) -> Result<DiffReport> {
    let root = git_repo_root(dir)
        .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;

    let (title, raw_body) = match mode {
        DiffMode::WorkingTree => {
            let mut stat_cmd = git_cmd(&root);
            stat_cmd.args(["diff", "--stat", "--no-color"]);
            let stat = run_git_text(stat_cmd, "git diff --stat")?;

            let mut diff_cmd = git_cmd(&root);
            diff_cmd.args(["diff", "--no-color"]);
            let patch = run_git_text(diff_cmd, "git diff")?;

            let mut untracked_cmd = git_cmd(&root);
            untracked_cmd.args(["ls-files", "--others", "--exclude-standard"]);
            let untracked = run_git_text(untracked_cmd, "git ls-files")?;

            let mut combined = String::new();
            if !stat.trim().is_empty() {
                combined.push_str(stat.trim_end());
                combined.push_str("\n\n");
            }
            if !patch.trim().is_empty() {
                combined.push_str(patch.trim_end());
            }
            let untracked_list: Vec<&str> =
                untracked.lines().filter(|l| !l.trim().is_empty()).collect();
            if !untracked_list.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\n\n");
                }
                combined.push_str(&format!("Untracked files ({}):\n", untracked_list.len()));
                for file in untracked_list.iter().take(40) {
                    combined.push_str(&format!("+ {file}\n"));
                }
                if untracked_list.len() > 40 {
                    combined.push_str(&format!("  ... and {} more\n", untracked_list.len() - 40));
                }
            }
            ("git diff (working tree)".to_string(), combined)
        }
        DiffMode::Staged => {
            let mut cmd = git_cmd(&root);
            cmd.args(["diff", "--cached", "--no-color"]);
            let patch = run_git_text(cmd, "git diff --cached")?;
            ("git diff --staged".to_string(), patch)
        }
        DiffMode::Stat => {
            let mut cmd = git_cmd(&root);
            cmd.args(["diff", "--stat", "--no-color"]);
            let mut stat = run_git_text(cmd, "git diff --stat")?;
            let mut untracked_cmd = git_cmd(&root);
            untracked_cmd.args(["ls-files", "--others", "--exclude-standard"]);
            let untracked = run_git_text(untracked_cmd, "git ls-files")?;
            let untracked_list: Vec<&str> =
                untracked.lines().filter(|l| !l.trim().is_empty()).collect();
            if !untracked_list.is_empty() {
                if !stat.is_empty() && !stat.ends_with('\n') {
                    stat.push('\n');
                }
                stat.push_str(&format!("\nUntracked ({}):\n", untracked_list.len()));
                for file in untracked_list.iter().take(40) {
                    stat.push_str(&format!("+ {file}\n"));
                }
            }
            ("git diff --stat".to_string(), stat)
        }
        DiffMode::Checkpoint(target) => {
            let checkpoints = list_checkpoints(&root, tab)?;
            let chosen = find_checkpoint(&checkpoints, target.as_deref())
                .ok_or_else(|| RuntimeError::Adapter("no checkpoint found for this tab".into()))?;
            let current_tree = snapshot_working_tree(&root)?;
            let mut cmd = git_cmd(&root);
            cmd.args(["diff", "--no-color", &chosen.tree_oid, &current_tree]);
            let patch = run_git_text(cmd, "git diff checkpoint")?;
            let short = &chosen.commit_oid[..8.min(chosen.commit_oid.len())];
            (format!("git diff checkpoint {short}"), patch)
        }
        DiffMode::Turn(target) => {
            let checkpoints = list_checkpoints(&root, tab)?;
            let pairs = turn_pairs(&checkpoints);
            let index = match target
                .as_deref()
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
            {
                None => 1usize,
                Some(raw) => raw.parse::<usize>().map_err(|_| {
                    RuntimeError::Adapter(format!("turn diff expects a number, got {raw:?}"))
                })?,
            };
            if index == 0 || index > pairs.len() {
                return Err(RuntimeError::Adapter(format!(
                    "no turn #{index}; {} completed turn(s) have paired checkpoints",
                    pairs.len()
                )));
            }
            let (pre, post) = &pairs[pairs.len() - index];
            let mut cmd = git_cmd(&root);
            cmd.args(["diff", "--no-color", &pre.tree_oid, &post.tree_oid]);
            let patch = run_git_text(cmd, "git diff turn")?;
            (format!("git diff turn {index} · {}", pre.label), patch)
        }
        DiffMode::Ref(git_ref) => {
            let git_ref = git_ref.trim();
            if git_ref.is_empty() || git_ref.starts_with('-') {
                return Err(RuntimeError::Adapter(format!(
                    "invalid git ref {git_ref:?}"
                )));
            }
            let mut cmd = git_cmd(&root);
            cmd.args(["diff", "--no-color", git_ref, "--"]);
            let patch = run_git_text(cmd, "git diff <ref>")?;
            (format!("git diff {git_ref}"), patch)
        }
    };

    if raw_body.trim().is_empty() {
        return Ok(DiffReport {
            title,
            body: "working tree is clean (no differences)".into(),
            truncated: false,
            empty: true,
        });
    }
    let (body, truncated) = cap_diff_body(raw_body.trim_end().to_string());
    Ok(DiffReport {
        title,
        body,
        truncated,
        empty: false,
    })
}

/// Pair each pre-turn checkpoint with the `after …` checkpoint created when
/// that turn settled. Safety (`pre-undo …`) and unpaired checkpoints are
/// skipped; the result is ordered oldest → newest.
fn turn_pairs(checkpoints: &[GitCheckpoint]) -> Vec<(GitCheckpoint, GitCheckpoint)> {
    let mut chronological: Vec<&GitCheckpoint> = checkpoints.iter().collect();
    chronological.reverse();
    let mut pairs = Vec::new();
    for (index, checkpoint) in chronological.iter().enumerate() {
        if checkpoint.label.starts_with("after ") || checkpoint.label.starts_with("pre-undo") {
            continue;
        }
        let expected = checkpoint_label(&format!("after {}", checkpoint.label));
        if let Some(post) = chronological[index + 1..]
            .iter()
            .find(|candidate| candidate.label == expected)
        {
            pairs.push(((*checkpoint).clone(), (*post).clone()));
        }
    }
    pairs
}

/// List all Git worktrees attached to this repository.
pub fn list_worktrees(dir: &Path) -> Result<Vec<WorktreeInfo>> {
    let root = git_repo_root(dir)
        .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;
    let mut cmd = git_cmd(&root);
    cmd.args(["worktree", "list", "--porcelain"]);
    let text = run_git_text(cmd, "git worktree list")?;
    let mut out = Vec::new();
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_head: Option<String> = None;
    let mut cur_branch: Option<String> = None;

    let flush = |out: &mut Vec<WorktreeInfo>,
                 path: &mut Option<PathBuf>,
                 head: &mut Option<String>,
                 branch: &mut Option<String>| {
        if let Some(p) = path.take() {
            let is_main = out.is_empty();
            out.push(WorktreeInfo {
                path: p,
                branch: branch.take(),
                head: head.take(),
                is_main,
            });
        } else {
            *head = None;
            *branch = None;
        }
    };

    for line in text.lines() {
        if line.trim().is_empty() {
            flush(&mut out, &mut cur_path, &mut cur_head, &mut cur_branch);
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(path.trim()));
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            let h = head.trim();
            cur_head = Some(h[..8.min(h.len())].to_string());
        } else if let Some(branch) = line.strip_prefix("branch ") {
            let b = branch.trim();
            cur_branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        } else if line.trim() == "detached" {
            cur_branch = Some("(detached)".to_string());
        }
    }
    flush(&mut out, &mut cur_path, &mut cur_head, &mut cur_branch);
    Ok(out)
}

/// Create an isolated Git worktree under `<state_dir>/worktrees/<name>` on
/// branch `morpheus/<name>`.
pub fn create_worktree(
    dir: &Path,
    state_dir: &Path,
    name: &str,
    base: Option<&str>,
) -> Result<WorktreeInfo> {
    let root = git_repo_root(dir)
        .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;
    if !has_git_head(&root) {
        return Err(RuntimeError::Adapter(
            "cannot create a worktree before the repository has at least one commit (HEAD is unborn)".into(),
        ));
    }
    let seg = sanitize_ref_segment(name, "");
    if seg.is_empty() {
        return Err(RuntimeError::Adapter(
            "worktree name must contain alphanumeric characters".into(),
        ));
    }
    if let Some(b) = base.map(str::trim).filter(|s| !s.is_empty()) {
        if b.starts_with('-') {
            return Err(RuntimeError::Adapter(format!("invalid base ref {b:?}")));
        }
    }
    let worktrees_root = state_dir.join("worktrees");
    std::fs::create_dir_all(&worktrees_root)?;
    let target_path = worktrees_root.join(&seg);
    let branch = format!("morpheus/{seg}");

    // Check if the branch already exists.
    let branch_exists = git_cmd(&root)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .is_ok_and(|out| out.status.success());

    let mut cmd = git_cmd(&root);
    if branch_exists {
        cmd.args(["worktree", "add"]);
        cmd.arg(&target_path).arg(&branch);
    } else {
        cmd.args(["worktree", "add", "-b", &branch]);
        cmd.arg(&target_path);
        if let Some(b) = base.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.arg(b);
        }
    }
    let _ = run_git_text(cmd, "git worktree add")?;

    let head = git_branch_label(&target_path);
    Ok(WorktreeInfo {
        path: std::fs::canonicalize(&target_path).unwrap_or(target_path),
        branch: Some(branch),
        head,
        is_main: false,
    })
}

/// Resolve a worktree by name, branch suffix, `"main"`, or path.
pub fn resolve_worktree(dir: &Path, query: &str) -> Result<WorktreeInfo> {
    let worktrees = list_worktrees(dir)?;
    let q = query.trim();
    if q.eq_ignore_ascii_case("main") {
        if let Some(main) = worktrees.iter().find(|w| w.is_main) {
            return Ok(main.clone());
        }
    }
    let seg = sanitize_ref_segment(q, "");
    let morpheus_branch = format!("morpheus/{seg}");
    worktrees
        .into_iter()
        .find(|w| {
            w.branch.as_deref() == Some(q)
                || w.branch.as_deref() == Some(morpheus_branch.as_str())
                || w.path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == q || n == seg)
                || w.path.to_string_lossy() == q
        })
        .ok_or_else(|| {
            RuntimeError::Adapter(format!(
                "no worktree matching {q:?}; run `/worktree` to list worktrees"
            ))
        })
}

/// Remove a non-main Git worktree safely (refuses dirty worktrees unless `force`).
pub fn remove_worktree(dir: &Path, query: &str, force: bool) -> Result<PathBuf> {
    let root = git_repo_root(dir)
        .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;
    let target = resolve_worktree(&root, query)?;
    if target.is_main {
        return Err(RuntimeError::Adapter(
            "cannot remove the main repository worktree".into(),
        ));
    }
    let mut cmd = git_cmd(&root);
    cmd.args(["worktree", "remove"]);
    if force {
        cmd.arg("--force");
    }
    cmd.arg(&target.path);
    let _ = run_git_text(cmd, "git worktree remove")?;
    Ok(target.path)
}

/// Summary of integrating one isolated step worktree into the base workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeIntegrationOutcome {
    pub step_id: String,
    pub worktree_id: String,
    pub paths_applied: Vec<String>,
    pub paths_deleted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeDeltaEntry {
    Present { mode: String, oid: String },
    Deleted,
}

#[derive(Debug, Clone)]
struct WorktreeEntry {
    root: PathBuf,
    preserved: bool,
}

fn reject_symlink(path: &Path, label: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(RuntimeError::Integrity(format!(
            "{label} must not be a symlink: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn ensure_real_dir(path: &Path, label: &str) -> Result<()> {
    reject_symlink(path, label)?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(RuntimeError::Adapter(format!(
                    "{label} is not a directory: {}",
                    path.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path)?;
        }
        Err(err) => return Err(err.into()),
    }
    reject_symlink(path, label)?;
    Ok(())
}

fn validate_relative_repo_path(rel: &str) -> Result<()> {
    if rel.is_empty() {
        return Err(RuntimeError::Integrity(
            "empty path in git tree delta".into(),
        ));
    }
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                if seg == ".git" {
                    return Err(RuntimeError::Integrity(format!(
                        "refusing to mutate .git path: {rel:?}"
                    )));
                }
            }
            _ => {
                return Err(RuntimeError::Integrity(format!(
                    "unsafe path in git tree delta: {rel:?}"
                )));
            }
        }
    }
    Ok(())
}

fn diff_tree_entries(
    root: &Path,
    from_tree: &str,
    to_tree: &str,
) -> Result<BTreeMap<String, TreeDeltaEntry>> {
    if from_tree == to_tree {
        return Ok(BTreeMap::new());
    }
    let output = git_cmd(root)
        .args([
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-abbrev",
            from_tree,
            to_tree,
        ])
        .output()
        .map_err(|err| RuntimeError::Adapter(format!("git diff-tree failed: {err}")))?;
    if !output.status.success() {
        return Err(RuntimeError::Adapter(format!(
            "git diff-tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut delta = BTreeMap::new();
    let mut parts = output.stdout.split(|&b| b == 0);
    while let Some(meta_bytes) = parts.next() {
        if meta_bytes.is_empty() {
            continue;
        }
        let meta = std::str::from_utf8(meta_bytes).map_err(|err| {
            RuntimeError::Adapter(format!("git diff-tree metadata is not UTF-8: {err}"))
        })?;
        let Some(rest) = meta.strip_prefix(':') else {
            return Err(RuntimeError::Adapter(format!(
                "unexpected git diff-tree header: {meta:?}"
            )));
        };
        let mut fields = rest.split_ascii_whitespace();
        let _old_mode = fields.next();
        let Some(new_mode) = fields.next() else {
            return Err(RuntimeError::Adapter(format!(
                "malformed git diff-tree entry: {meta:?}"
            )));
        };
        let _old_oid = fields.next();
        let Some(new_oid) = fields.next() else {
            return Err(RuntimeError::Adapter(format!(
                "malformed git diff-tree entry: {meta:?}"
            )));
        };
        let Some(status) = fields.next() else {
            return Err(RuntimeError::Adapter(format!(
                "malformed git diff-tree entry: {meta:?}"
            )));
        };
        let Some(path_bytes) = parts.next() else {
            return Err(RuntimeError::Adapter(
                "git diff-tree missing path after metadata".into(),
            ));
        };
        let path = std::str::from_utf8(path_bytes)
            .map_err(|err| {
                RuntimeError::Adapter(format!("git diff-tree path is not UTF-8: {err}"))
            })?
            .to_string();
        let entry = if status == "D" || new_mode == "000000" {
            TreeDeltaEntry::Deleted
        } else {
            TreeDeltaEntry::Present {
                mode: new_mode.to_string(),
                oid: new_oid.to_string(),
            }
        };
        delta.insert(path, entry);
    }
    Ok(delta)
}

fn is_strict_ancestor(ancestor: &str, descendant: &str) -> bool {
    descendant.len() > ancestor.len()
        && descendant.starts_with(ancestor)
        && descendant.as_bytes().get(ancestor.len()) == Some(&b'/')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AncestorWalk {
    AllDirs,
    MissingOrNonDir,
}

fn check_repo_ancestors_no_symlinks(root: &Path, rel: &str, action: &str) -> Result<AncestorWalk> {
    check_repo_ancestors_no_symlinks_allowing(root, rel, action, &HashSet::new())
}

fn check_repo_ancestors_no_symlinks_allowing(
    root: &Path,
    rel: &str,
    action: &str,
    allowed_symlinks_to_remove: &HashSet<String>,
) -> Result<AncestorWalk> {
    validate_relative_repo_path(rel)?;
    let components: Vec<_> = Path::new(rel).components().collect();
    let mut cur = root.to_path_buf();
    let mut cur_rel = String::new();
    for comp in &components[..components.len().saturating_sub(1)] {
        let seg = comp.as_os_str().to_string_lossy();
        if !cur_rel.is_empty() {
            cur_rel.push('/');
        }
        cur_rel.push_str(&seg);
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if allowed_symlinks_to_remove.contains(&cur_rel) {
                    return Ok(AncestorWalk::MissingOrNonDir);
                }
                return Err(RuntimeError::Integrity(format!(
                    "refusing to traverse symlink ancestor while {action} {rel:?}: {}",
                    cur.display()
                )));
            }
            Ok(meta) if !meta.is_dir() => return Ok(AncestorWalk::MissingOrNonDir),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AncestorWalk::MissingOrNonDir);
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(AncestorWalk::AllDirs)
}

fn materialize_step_subdir(wt_root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut cur = wt_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                if seg == ".git" {
                    return Err(RuntimeError::Integrity(format!(
                        "step workspace subdirectory must not traverse .git: {}",
                        rel.display()
                    )));
                }
                cur.push(seg);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(RuntimeError::Integrity(format!(
                            "step workspace subdirectory component must not be a symlink: {}",
                            cur.display()
                        )));
                    }
                    Ok(meta) if !meta.is_dir() => {
                        return Err(RuntimeError::Adapter(format!(
                            "step workspace subdirectory component is not a directory: {}",
                            cur.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            _ => {
                return Err(RuntimeError::Integrity(format!(
                    "unsafe step workspace subdirectory: {}",
                    rel.display()
                )));
            }
        }
    }
    match std::fs::symlink_metadata(&cur) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(RuntimeError::Integrity(format!(
                "step workspace subdirectory must not be a symlink: {}",
                cur.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(RuntimeError::Adapter(format!(
                "step workspace subdirectory is not a directory: {}",
                cur.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&cur)?;
            reject_symlink(&cur, "step workspace subdirectory")?;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(cur)
}

fn remove_repo_file_and_prune(root: &Path, rel: &str) -> Result<()> {
    if check_repo_ancestors_no_symlinks(root, rel, "removing")? != AncestorWalk::AllDirs {
        return Ok(());
    }
    let full = root.join(rel);
    match std::fs::symlink_metadata(&full) {
        Ok(meta) => {
            if meta.is_file() || meta.file_type().is_symlink() {
                std::fs::remove_file(&full)?;
            } else if meta.is_dir() {
                std::fs::remove_dir_all(&full)?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    let mut parent = full.parent();
    while let Some(dir_path) = parent {
        if dir_path == root {
            break;
        }
        if std::fs::remove_dir(dir_path).is_err() {
            break;
        }
        parent = dir_path.parent();
    }
    Ok(())
}

fn checkout_paths_from_tree(root: &Path, tree_oid: &str, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    for rel in paths {
        let _ = check_repo_ancestors_no_symlinks(root, rel, "checking out")?;
    }
    let tmp_idx = TempIndexGuard::new();
    let mut read_tree = git_cmd(root);
    read_tree
        .env("GIT_INDEX_FILE", tmp_idx.path())
        .args(["read-tree", tree_oid]);
    let _ = run_git_text(read_tree, "git read-tree (worktree integrate)")?;

    let mut checkout = git_cmd(root);
    checkout
        .env("GIT_INDEX_FILE", tmp_idx.path())
        .args(["checkout-index", "-f", "--stdin", "-z"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = checkout
        .spawn()
        .map_err(|err| RuntimeError::Adapter(format!("git checkout-index spawn failed: {err}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        for path in paths {
            stdin.write_all(path.as_bytes()).map_err(|err| {
                RuntimeError::Adapter(format!("git checkout-index stdin write failed: {err}"))
            })?;
            stdin.write_all(&[0]).map_err(|err| {
                RuntimeError::Adapter(format!("git checkout-index stdin write failed: {err}"))
            })?;
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|err| RuntimeError::Adapter(format!("git checkout-index wait failed: {err}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RuntimeError::Adapter(format!(
            "git checkout-index failed: {}",
            if stderr.is_empty() {
                format!("git exited with {}", out.status)
            } else {
                stderr
            }
        )));
    }
    Ok(())
}

/// Coordinator for one parallel-writer wave executing in detached Git worktrees.
///
/// Captures an atomic pre-wave rollback checkpoint pinning the exact current
/// working tree (including uncommitted edits from earlier waves) without
/// mutating `HEAD` or `.git/index`. Each step runs in its own detached
/// worktree checked out at that checkpoint commit, integrates deterministically
/// with exact path-delta conflict detection, and rolls back atomically on
/// conflict while preserving the conflicted worktree on disk for inspection.
#[derive(Debug)]
pub struct WorktreeWave {
    repo_root: PathBuf,
    base_rel_subdir: Option<PathBuf>,
    worktrees_root: PathBuf,
    wave_dir: PathBuf,
    checkpoint: GitCheckpoint,
    base_commit_oid: String,
    base_tree_oid: String,
    next_seq: u64,
    worktrees: BTreeMap<String, WorktreeEntry>,
    step_owners: BTreeMap<String, String>,
}

impl WorktreeWave {
    /// Start an isolated worktree wave for `base_dir` under
    /// `<state_dir>/worktrees/plan-<wave_id>`.
    pub fn begin(base_dir: &Path, state_dir: &Path, tab: &str, wave_id: &str) -> Result<Self> {
        reject_symlink(base_dir, "workspace directory")?;
        reject_symlink(state_dir, "state directory")?;
        let repo_root = git_repo_root(base_dir)
            .ok_or_else(|| RuntimeError::Adapter("not inside a git repository".into()))?;
        if !has_head_commit(&repo_root) {
            return Err(RuntimeError::Adapter(
                "git repository has no HEAD commit".into(),
            ));
        }

        let canon_root = std::fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
        let canon_base = std::fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
        let base_rel_subdir = canon_base
            .strip_prefix(&canon_root)
            .ok()
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(Path::to_path_buf);

        let wave_seg = sanitize_ref_segment(wave_id, "wave");
        let worktrees_root = state_dir.join("worktrees");
        ensure_real_dir(&worktrees_root, "worktrees directory")?;
        let wave_dir = worktrees_root.join(format!("plan-{wave_seg}"));
        ensure_real_dir(&wave_dir, "worktree wave directory")?;

        let checkpoint =
            create_checkpoint(&repo_root, tab, &format!("pre-worktree-wave {wave_seg}"))?;
        let base_commit_oid = checkpoint.commit_oid.clone();
        let base_tree_oid = checkpoint.tree_oid.clone();

        Ok(Self {
            repo_root,
            base_rel_subdir,
            worktrees_root,
            wave_dir,
            checkpoint,
            base_commit_oid,
            base_tree_oid,
            next_seq: 1,
            worktrees: BTreeMap::new(),
            step_owners: BTreeMap::new(),
        })
    }

    /// The pre-wave rollback checkpoint pinned by [`Self::begin`].
    pub fn checkpoint(&self) -> &GitCheckpoint {
        &self.checkpoint
    }

    /// Paths of conflicted worktrees preserved on disk for operator inspection.
    pub fn preserved_worktrees(&self) -> Vec<PathBuf> {
        self.worktrees
            .values()
            .filter(|entry| entry.preserved)
            .map(|entry| entry.root.clone())
            .collect()
    }

    /// Create a detached isolated Git worktree for `step_id` checked out at the
    /// wave's pre-wave checkpoint commit.
    pub fn prepare_step(&mut self, step_id: &str) -> Result<(String, PathBuf)> {
        ensure_real_dir(&self.worktrees_root, "worktrees directory")?;
        ensure_real_dir(&self.wave_dir, "worktree wave directory")?;

        let step_seg = sanitize_ref_segment(step_id, "step");
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let worktree_id = format!("{step_seg}-{seq}");
        let wt_root = self.wave_dir.join(&worktree_id);

        match std::fs::symlink_metadata(&wt_root) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RuntimeError::Integrity(format!(
                    "worktree target must not be a symlink: {}",
                    wt_root.display()
                )));
            }
            Ok(_) => {
                return Err(RuntimeError::Adapter(format!(
                    "worktree target path already exists: {}",
                    wt_root.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let mut cmd = git_cmd(&self.repo_root);
        cmd.args(["worktree", "add", "--detach"])
            .arg(&wt_root)
            .arg(&self.base_commit_oid);
        let _ = run_git_text(cmd, "git worktree add --detach")?;

        let cleanup_new_wt = |repo_root: &Path, wt_root: &Path| {
            let removed = git_cmd(repo_root)
                .args(["worktree", "remove", "--force"])
                .arg(wt_root)
                .output()
                .is_ok_and(|out| out.status.success());
            if !removed && wt_root.exists() {
                let _ = std::fs::remove_dir_all(wt_root);
                let _ = git_cmd(repo_root).args(["worktree", "prune"]).output();
            }
        };

        if let Err(err) = reject_symlink(&wt_root, "step worktree directory") {
            cleanup_new_wt(&self.repo_root, &wt_root);
            return Err(err);
        }
        let step_workspace = match &self.base_rel_subdir {
            Some(rel) => match materialize_step_subdir(&wt_root, rel) {
                Ok(sub) => sub,
                Err(err) => {
                    cleanup_new_wt(&self.repo_root, &wt_root);
                    return Err(err);
                }
            },
            None => wt_root.clone(),
        };

        self.worktrees.insert(
            worktree_id.clone(),
            WorktreeEntry {
                root: wt_root,
                preserved: false,
            },
        );
        Ok((worktree_id, step_workspace))
    }

    /// Integrate `worktree_id` into `repo_root` with exact path-delta conflict
    /// detection. On conflict, marks the worktree preserved and returns `Err`
    /// without modifying `repo_root`.
    pub fn integrate(
        &mut self,
        step_id: &str,
        worktree_id: &str,
    ) -> std::result::Result<WorktreeIntegrationOutcome, String> {
        let wt_root = self
            .worktrees
            .get(worktree_id)
            .map(|entry| entry.root.clone())
            .ok_or_else(|| format!("unknown worktree {worktree_id:?} for step {step_id}"))?;

        let wt_snapshot = snapshot_working_tree_detailed(&wt_root).map_err(|e| e.to_string())?;
        if !wt_snapshot.excluded_untracked.is_empty() {
            if let Some(entry) = self.worktrees.get_mut(worktree_id) {
                entry.preserved = true;
            }
            let mut excluded: Vec<&str> = wt_snapshot
                .excluded_untracked
                .iter()
                .map(String::as_str)
                .collect();
            excluded.sort_unstable();
            return Err(format!(
                "step worktree produced unsnapshotted untracked file(s) exceeding checkpoint limits: {}; preserved worktree: {}; rollback checkpoint: {}",
                excluded.join(", "),
                wt_root.display(),
                self.checkpoint.id
            ));
        }
        let wt_tree = wt_snapshot.tree_oid;
        let current_base_snapshot =
            snapshot_working_tree_detailed(&self.repo_root).map_err(|e| e.to_string())?;
        let current_base_tree = current_base_snapshot.tree_oid;

        let step_delta = diff_tree_entries(&self.repo_root, &self.base_tree_oid, &wt_tree)
            .map_err(|e| e.to_string())?;
        let base_delta =
            diff_tree_entries(&self.repo_root, &self.base_tree_oid, &current_base_tree)
                .map_err(|e| e.to_string())?;

        let mut conflicts = Vec::new();
        for (path, step_entry) in &step_delta {
            if let Some(base_entry) = base_delta.get(path) {
                if step_entry != base_entry {
                    let owner = self
                        .step_owners
                        .get(path)
                        .map(|owner| format!("step {owner}"))
                        .unwrap_or_else(|| "external workspace change".to_string());
                    conflicts.push(format!("{path} (already changed by {owner})"));
                }
            }
            for excluded in &current_base_snapshot.excluded_untracked {
                if path == excluded {
                    conflicts.push(format!(
                        "{path} (collides with unsnapshotted untracked file in base workspace)"
                    ));
                } else if is_strict_ancestor(path, excluded) || is_strict_ancestor(excluded, path) {
                    conflicts.push(format!(
                        "{path} (collides with unsnapshotted untracked file {excluded} in base workspace)"
                    ));
                }
            }
        }
        for (step_path, step_entry) in &step_delta {
            for (base_path, base_entry) in &base_delta {
                let prefix_conflict = (matches!(base_entry, TreeDeltaEntry::Present { .. })
                    && is_strict_ancestor(base_path, step_path))
                    || (matches!(step_entry, TreeDeltaEntry::Present { .. })
                        && is_strict_ancestor(step_path, base_path));
                if prefix_conflict {
                    let owner = self
                        .step_owners
                        .get(base_path)
                        .map(|owner| format!("step {owner}"))
                        .unwrap_or_else(|| "external workspace change".to_string());
                    conflicts.push(format!(
                        "{step_path} (collides with {base_path} from {owner})"
                    ));
                }
            }
        }

        if !conflicts.is_empty() {
            if let Some(entry) = self.worktrees.get_mut(worktree_id) {
                entry.preserved = true;
            }
            return Err(format!(
                "conflicting path(s): {}; preserved worktree: {}; rollback checkpoint: {}",
                conflicts.join(", "),
                wt_root.display(),
                self.checkpoint.id
            ));
        }

        let mut paths_applied = Vec::new();
        let mut paths_deleted = Vec::new();
        for (path, entry) in &step_delta {
            validate_relative_repo_path(path).map_err(|e| e.to_string())?;
            if base_delta.get(path) == Some(entry) {
                continue;
            }
            match entry {
                TreeDeltaEntry::Present { .. } => paths_applied.push(path.clone()),
                TreeDeltaEntry::Deleted => paths_deleted.push(path.clone()),
            }
        }

        let deleted_set: HashSet<String> = paths_deleted.iter().cloned().collect();
        for rel in &paths_deleted {
            check_repo_ancestors_no_symlinks(&self.repo_root, rel, "removing")
                .map_err(|e| e.to_string())?;
        }
        for rel in &paths_applied {
            check_repo_ancestors_no_symlinks_allowing(
                &self.repo_root,
                rel,
                "checking out",
                &deleted_set,
            )
            .map_err(|e| e.to_string())?;
        }

        for rel in &paths_deleted {
            remove_repo_file_and_prune(&self.repo_root, rel).map_err(|e| e.to_string())?;
        }
        checkout_paths_from_tree(&self.repo_root, &wt_tree, &paths_applied)
            .map_err(|e| e.to_string())?;

        for path in paths_applied.iter().chain(paths_deleted.iter()) {
            self.step_owners
                .entry(path.clone())
                .or_insert_with(|| step_id.to_string());
        }

        self.remove_tracked_worktree(worktree_id);

        Ok(WorktreeIntegrationOutcome {
            step_id: step_id.to_string(),
            worktree_id: worktree_id.to_string(),
            paths_applied,
            paths_deleted,
        })
    }

    /// Atomically restore `repo_root` to the wave's pre-wave `base_tree_oid`
    /// without mutating `HEAD` or `.git/index`, preserving conflicted worktrees.
    pub fn rollback(&mut self) -> Result<()> {
        let current_snapshot = snapshot_working_tree_detailed(&self.repo_root)?;
        if current_snapshot.tree_oid != self.base_tree_oid {
            let delta = diff_tree_entries(
                &self.repo_root,
                &current_snapshot.tree_oid,
                &self.base_tree_oid,
            )?;
            let mut to_delete = Vec::new();
            let mut to_restore = Vec::new();
            for (path, entry) in &delta {
                validate_relative_repo_path(path)?;
                match entry {
                    TreeDeltaEntry::Deleted => to_delete.push(path.clone()),
                    TreeDeltaEntry::Present { .. } => to_restore.push(path.clone()),
                }
            }
            let mut unchanged_excluded: HashSet<String> = HashSet::new();
            if !current_snapshot.excluded_untracked.is_empty() {
                for rel in &to_delete {
                    for excluded in &current_snapshot.excluded_untracked {
                        if rel == excluded
                            || is_strict_ancestor(rel, excluded)
                            || is_strict_ancestor(excluded, rel)
                        {
                            return Err(RuntimeError::Integrity(format!(
                                "refusing to delete path {rel:?} colliding with unsnapshotted untracked file {excluded:?} during wave rollback"
                            )));
                        }
                    }
                }
                for rel in &to_restore {
                    for excluded in &current_snapshot.excluded_untracked {
                        if rel == excluded {
                            if working_file_matches_tree_entry(
                                &self.repo_root,
                                &self.base_tree_oid,
                                rel,
                            )? {
                                unchanged_excluded.insert(rel.clone());
                            } else {
                                return Err(RuntimeError::Integrity(format!(
                                    "refusing to overwrite unsnapshotted untracked file {rel:?} during wave rollback"
                                )));
                            }
                        } else if is_strict_ancestor(rel, excluded)
                            || is_strict_ancestor(excluded, rel)
                        {
                            return Err(RuntimeError::Integrity(format!(
                                "refusing to restore path {rel:?} colliding with unsnapshotted untracked file {excluded:?} during wave rollback"
                            )));
                        }
                    }
                }
            }
            let to_delete_set: HashSet<String> = to_delete.iter().cloned().collect();
            for rel in &to_delete {
                let _ = check_repo_ancestors_no_symlinks(&self.repo_root, rel, "removing")?;
            }
            for rel in &to_restore {
                let _ = check_repo_ancestors_no_symlinks_allowing(
                    &self.repo_root,
                    rel,
                    "checking out",
                    &to_delete_set,
                )?;
            }
            for rel in &to_delete {
                remove_repo_file_and_prune(&self.repo_root, rel)?;
            }
            let filtered_restore: Vec<String> = to_restore
                .into_iter()
                .filter(|rel| !unchanged_excluded.contains(rel))
                .collect();
            checkout_paths_from_tree(&self.repo_root, &self.base_tree_oid, &filtered_restore)?;
        }
        self.step_owners.clear();
        Ok(())
    }

    /// Remove a single non-preserved temporary worktree.
    pub fn discard(&mut self, worktree_id: &str) {
        self.remove_tracked_worktree(worktree_id);
    }

    /// Remove all non-preserved temporary worktrees, prune empty wave
    /// directories, and run `git worktree prune`.
    pub fn finish(&mut self) {
        let removable: Vec<String> = self
            .worktrees
            .iter()
            .filter(|(_, entry)| !entry.preserved)
            .map(|(id, _)| id.clone())
            .collect();
        for id in removable {
            self.remove_tracked_worktree(&id);
        }
        let _ = git_cmd(&self.repo_root)
            .args(["worktree", "prune"])
            .output();
        let _ = std::fs::remove_dir(&self.wave_dir);
    }

    fn remove_tracked_worktree(&mut self, worktree_id: &str) {
        let Some(entry) = self.worktrees.get(worktree_id) else {
            return;
        };
        if entry.preserved {
            return;
        }
        let Some(entry) = self.worktrees.remove(worktree_id) else {
            return;
        };
        let removed = git_cmd(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&entry.root)
            .output()
            .is_ok_and(|out| out.status.success());
        if !removed && entry.root.exists() {
            let _ = std::fs::remove_dir_all(&entry.root);
            let _ = git_cmd(&self.repo_root)
                .args(["worktree", "prune"])
                .output();
        }
        let _ = std::fs::remove_dir(&self.wave_dir);
    }
}

impl Drop for WorktreeWave {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_labels_are_single_line_trimmed_and_capped() {
        assert_eq!(checkpoint_label("fix it\nsecond line"), "fix it");
        assert_eq!(checkpoint_label("   padded   "), "padded");
        assert_eq!(checkpoint_label("   "), "morpheus checkpoint");
        assert_eq!(checkpoint_label(&"x".repeat(100)).chars().count(), 72);
    }

    fn init_temp_repo(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-git-safety-{label}-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::write(dir.join(".gitignore"), "ignored.tmp\n").unwrap();
        std::fs::write(dir.join("hello.txt"), "v1\n").unwrap();
        let add = Command::new("git")
            .args(["add", "-A"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(add.success());
        let commit = Command::new("git")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(commit.success());
        dir
    }

    #[test]
    fn turn_diff_pairs_pre_and_post_checkpoints() {
        let repo = init_temp_repo("turn-diff");
        create_checkpoint(&repo, "main", "fix the bug").unwrap();
        std::fs::write(repo.join("hello.txt"), "v2-fixed\n").unwrap();
        create_checkpoint(&repo, "main", "after fix the bug").unwrap();
        create_checkpoint(&repo, "main", "unrelated follow-up").unwrap();
        std::fs::write(repo.join("hello.txt"), "v3\n").unwrap();
        create_checkpoint(&repo, "main", "after unrelated follow-up").unwrap();

        let latest = git_diff(&repo, "main", DiffMode::Turn(None)).unwrap();
        assert!(latest.title.contains("turn 1"), "{}", latest.title);
        assert!(latest.title.contains("unrelated follow-up"));
        assert!(latest.body.contains("+v3"));
        assert!(!latest.body.contains("+v2-fixed"));

        let previous = git_diff(&repo, "main", DiffMode::Turn(Some("2".into()))).unwrap();
        assert!(previous.title.contains("turn 2"));
        assert!(previous.body.contains("+v2-fixed"));
        assert!(!previous.body.contains("+v3"));

        let missing = git_diff(&repo, "main", DiffMode::Turn(Some("9".into())));
        assert!(missing.is_err(), "out-of-range turn must fail cleanly");
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn turn_diff_pairs_duplicate_prompts_positionally() {
        let repo = init_temp_repo("turn-dupes");
        create_checkpoint(&repo, "main", "same prompt").unwrap();
        std::fs::write(repo.join("hello.txt"), "first\n").unwrap();
        create_checkpoint(&repo, "main", "after same prompt").unwrap();
        create_checkpoint(&repo, "main", "same prompt").unwrap();
        std::fs::write(repo.join("hello.txt"), "second\n").unwrap();
        create_checkpoint(&repo, "main", "after same prompt").unwrap();

        let newest = git_diff(&repo, "main", DiffMode::Turn(None)).unwrap();
        assert!(newest.body.contains("+second"));
        assert!(!newest.body.contains("+first"));
        let older = git_diff(&repo, "main", DiffMode::Turn(Some("2".into()))).unwrap();
        assert!(older.body.contains("+first"));
        assert!(!older.body.contains("+second"));
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn checkpoint_diff_and_undo_preserve_ignored_and_restore_cleanly() {
        let repo = init_temp_repo("undo");
        std::fs::write(repo.join("ignored.tmp"), "keep-me\n").unwrap();

        let cp1 = create_checkpoint(&repo, "main", "before agent edit").unwrap();
        let listed = list_checkpoints(&repo, "main").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].commit_oid, cp1.commit_oid);

        // Simulate agent editing tracked file and creating a new untracked file.
        std::fs::write(repo.join("hello.txt"), "v2-broken\n").unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/new.txt"), "extra\n").unwrap();

        let diff_wt = git_diff(&repo, "main", DiffMode::WorkingTree).unwrap();
        assert!(!diff_wt.empty);
        assert!(diff_wt.body.contains("v2-broken"));
        assert!(diff_wt.body.contains("sub/new.txt"));

        let diff_cp = git_diff(&repo, "main", DiffMode::Checkpoint(None)).unwrap();
        assert!(!diff_cp.empty);
        assert!(diff_cp.body.contains("v2-broken"));
        assert!(diff_cp.body.contains("sub/new.txt"));

        // Undo back to cp1.
        let outcome = restore_checkpoint(&repo, "main", None).unwrap();
        assert_eq!(outcome.restored.commit_oid, cp1.commit_oid);
        assert!(outcome.safety_checkpoint.is_some());
        assert_eq!(outcome.files_removed, 1);
        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "v1\n"
        );
        assert!(!repo.join("sub/new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(repo.join("ignored.tmp")).unwrap(),
            "keep-me\n",
            ".gitignore'd files must never be deleted by /undo"
        );

        // Undo the undo using the pre-undo safety checkpoint!
        let safety_id = outcome.safety_checkpoint.unwrap().id;
        let redo = restore_checkpoint(&repo, "main", Some(&safety_id)).unwrap();
        assert_eq!(redo.restored.id, safety_id);
        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "v2-broken\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("sub/new.txt")).unwrap(),
            "extra\n"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn worktree_create_list_resolve_and_remove() {
        let repo = init_temp_repo("wt");
        let state_dir = std::env::temp_dir().join(format!(
            "morpheus-wt-state-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        std::fs::create_dir_all(&state_dir).unwrap();

        let created = create_worktree(&repo, &state_dir, "feature-x", None).unwrap();
        assert_eq!(created.branch.as_deref(), Some("morpheus/feature-x"));
        assert!(created.path.is_dir());

        let all = list_worktrees(&repo).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all[0].is_main);

        let resolved = resolve_worktree(&repo, "feature-x").unwrap();
        assert_eq!(resolved.branch.as_deref(), Some("morpheus/feature-x"));

        // Removing main must be refused.
        assert!(remove_worktree(&repo, "main", false).is_err());

        // Removing created worktree succeeds.
        let removed = remove_worktree(&repo, "feature-x", false).unwrap();
        assert_eq!(removed, resolved.path);
        assert_eq!(list_worktrees(&repo).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn diff_ref_rejects_option_injection() {
        let repo = init_temp_repo("ref-guard");
        assert!(git_diff(&repo, "main", DiffMode::Ref("--output=/tmp/pwn".into())).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    fn git_head_oid(repo: &Path) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn has_git_head_distinguishes_non_git_unborn_and_committed_repos() {
        let non_git = crate::test_support::temp_dir("no-git");
        assert!(!has_git_head(&non_git));
        let state = crate::test_support::temp_dir("no-git-state");
        assert!(WorktreeWave::begin(&non_git, &state, "main", "w1").is_err());

        let unborn = crate::test_support::temp_dir("unborn-git");
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&unborn)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!has_git_head(&unborn));
        assert!(WorktreeWave::begin(&unborn, &state, "main", "w1").is_err());
        let wt_err = create_worktree(&unborn, &state, "../escape-attempt", None)
            .expect_err("unborn git repo must reject worktree creation cleanly");
        assert!(
            wt_err.to_string().contains("unborn"),
            "unexpected error: {wt_err}"
        );
        let fsck = Command::new("git")
            .args(["fsck", "--no-progress"])
            .current_dir(&unborn)
            .output()
            .unwrap();
        assert!(
            fsck.status.success(),
            "git fsck must remain clean on unborn repo: {}",
            String::from_utf8_lossy(&fsck.stderr)
        );

        let committed = init_temp_repo("committed-head");
        assert!(has_git_head(&committed));

        let _ = std::fs::remove_dir_all(&non_git);
        let _ = std::fs::remove_dir_all(&unborn);
        let _ = std::fs::remove_dir_all(&committed);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn worktree_wave_clean_disjoint_parallel_integration_from_dirty_base() {
        let repo = init_temp_repo("wave-clean");
        let state_dir = crate::test_support::temp_dir("wave-clean-state");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/obsolete.txt"), "remove me\n").unwrap();
        std::fs::write(repo.join("keep_dirty.txt"), "pre-wave-untracked\n").unwrap();
        std::fs::write(repo.join("hello.txt"), "v1-dirty\n").unwrap();
        std::fs::write(repo.join("ignored.tmp"), "ignore-me\n").unwrap();

        let head_before = git_head_oid(&repo);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();

        let mut wave = WorktreeWave::begin(&repo, &state_dir, "main", "wave-1").unwrap();
        let (wt1_id, wt1_path) = wave.prepare_step("s1").unwrap();
        let (wt2_id, wt2_path) = wave.prepare_step("s2").unwrap();
        assert_ne!(wt1_path, wt2_path);
        assert_eq!(
            std::fs::read_to_string(wt1_path.join("hello.txt")).unwrap(),
            "v1-dirty\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt2_path.join("keep_dirty.txt")).unwrap(),
            "pre-wave-untracked\n"
        );

        // Step 1 edits tracked file, adds a nested new file, and deletes an existing file.
        std::fs::write(wt1_path.join("hello.txt"), "v2-from-s1\n").unwrap();
        std::fs::create_dir_all(wt1_path.join("nested/a")).unwrap();
        std::fs::write(wt1_path.join("nested/a/one.txt"), "one\n").unwrap();
        std::fs::remove_file(wt1_path.join("sub/obsolete.txt")).unwrap();

        // Step 2 adds a disjoint file.
        std::fs::write(wt2_path.join("two.txt"), "two\n").unwrap();

        let out1 = wave.integrate("s1", &wt1_id).unwrap();
        assert!(out1.paths_applied.contains(&"hello.txt".to_string()));
        assert!(out1.paths_applied.contains(&"nested/a/one.txt".to_string()));
        assert_eq!(out1.paths_deleted, vec!["sub/obsolete.txt".to_string()]);

        let out2 = wave.integrate("s2", &wt2_id).unwrap();
        assert_eq!(out2.paths_applied, vec!["two.txt".to_string()]);
        assert!(out2.paths_deleted.is_empty());

        wave.finish();

        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "v2-from-s1\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("nested/a/one.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("two.txt")).unwrap(),
            "two\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("keep_dirty.txt")).unwrap(),
            "pre-wave-untracked\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("ignored.tmp")).unwrap(),
            "ignore-me\n"
        );
        assert!(!repo.join("sub/obsolete.txt").exists());
        assert!(
            !repo.join("sub").exists(),
            "newly empty directory must be pruned"
        );

        // HEAD and .git/index must be completely untouched.
        assert_eq!(git_head_oid(&repo), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );

        // Temporary worktrees must be fully cleaned up.
        assert_eq!(list_worktrees(&repo).unwrap().len(), 1);
        assert!(!wt1_path.exists());
        assert!(!wt2_path.exists());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn worktree_wave_conflict_rolls_back_atomically_and_preserves_conflicted_worktree() {
        let repo = init_temp_repo("wave-conflict");
        let state_dir = crate::test_support::temp_dir("wave-conflict-state");
        std::fs::write(repo.join("hello.txt"), "pre-wave-dirty\n").unwrap();
        std::fs::write(repo.join("untracked_base.txt"), "keep-me\n").unwrap();

        let head_before = git_head_oid(&repo);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();

        let mut wave = WorktreeWave::begin(&repo, &state_dir, "main", "wave-conflict").unwrap();
        let checkpoint_id = wave.checkpoint().id.clone();
        let (wt1_id, wt1_path) = wave.prepare_step("s1").unwrap();
        let (wt2_id, wt2_path) = wave.prepare_step("s2").unwrap();
        let (wt3_id, wt3_path) = wave.prepare_step("s3").unwrap();

        // s1 edits hello.txt and creates a brand new file.
        std::fs::write(wt1_path.join("hello.txt"), "from-s1\n").unwrap();
        std::fs::write(wt1_path.join("s1_only.txt"), "created-by-s1\n").unwrap();

        // s2 edits hello.txt differently.
        std::fs::write(wt2_path.join("hello.txt"), "from-s2\n").unwrap();

        // s3 edits an unrelated file and will remain unintegrated.
        std::fs::write(wt3_path.join("s3_only.txt"), "created-by-s3\n").unwrap();

        wave.integrate("s1", &wt1_id).unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "from-s1\n"
        );
        assert!(repo.join("s1_only.txt").exists());

        let err = wave.integrate("s2", &wt2_id).unwrap_err();
        assert!(err.contains("hello.txt"), "{err}");
        assert!(err.contains("step s1"), "{err}");
        assert!(err.contains(&wt2_path.display().to_string()), "{err}");
        assert!(err.contains(&checkpoint_id), "{err}");

        // Repo must NOT have s2's conflicting content before rollback.
        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "from-s1\n"
        );

        wave.rollback().unwrap();
        wave.discard(&wt3_id);
        wave.finish();

        // Base workspace restored atomically to pre-wave dirty state.
        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "pre-wave-dirty\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("untracked_base.txt")).unwrap(),
            "keep-me\n"
        );
        assert!(!repo.join("s1_only.txt").exists());
        assert!(!repo.join("s3_only.txt").exists());
        assert_eq!(git_head_oid(&repo), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );

        // Conflicted worktree s2 is preserved on disk; s1 and s3 are cleaned up.
        assert!(wt2_path.is_dir());
        assert_eq!(
            std::fs::read_to_string(wt2_path.join("hello.txt")).unwrap(),
            "from-s2\n"
        );
        assert!(!wt1_path.exists());
        assert!(!wt3_path.exists());
        assert_eq!(wave.preserved_worktrees(), vec![wt2_path.clone()]);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn worktree_wave_allows_identical_overlapping_edits_and_deletions() {
        let repo = init_temp_repo("wave-identical");
        let state_dir = crate::test_support::temp_dir("wave-identical-state");
        std::fs::write(repo.join("obsolete.txt"), "bye\n").unwrap();

        let mut wave = WorktreeWave::begin(&repo, &state_dir, "main", "wave-same").unwrap();
        let (wt1_id, wt1_path) = wave.prepare_step("s1").unwrap();
        let (wt2_id, wt2_path) = wave.prepare_step("s2").unwrap();

        std::fs::write(wt1_path.join("hello.txt"), "convergent\n").unwrap();
        std::fs::remove_file(wt1_path.join("obsolete.txt")).unwrap();
        std::fs::write(wt2_path.join("hello.txt"), "convergent\n").unwrap();
        std::fs::remove_file(wt2_path.join("obsolete.txt")).unwrap();

        wave.integrate("s1", &wt1_id).unwrap();
        wave.integrate("s2", &wt2_id).unwrap();
        wave.finish();

        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "convergent\n"
        );
        assert!(!repo.join("obsolete.txt").exists());
        assert_eq!(list_worktrees(&repo).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_wave_rejects_symlinked_worktrees_dir() {
        use std::os::unix::fs::symlink;

        let repo = init_temp_repo("wave-symlink");
        let state_dir = crate::test_support::temp_dir("wave-symlink-state");
        let target = crate::test_support::temp_dir("wave-symlink-target");
        symlink(&target, state_dir.join("worktrees")).unwrap();

        let err = WorktreeWave::begin(&repo, &state_dir, "main", "w1").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_wave_rejects_symlink_replacement_vs_deleted_child_without_touching_outside() {
        use std::os::unix::fs::symlink;

        let repo = init_temp_repo("wave-symlink-vs-del");
        let state_dir = crate::test_support::temp_dir("wave-symlink-vs-del-state");
        let outside_dir = crate::test_support::temp_dir("wave-symlink-vs-del-outside");
        let outside_victim = outside_dir.join("victim.txt");
        std::fs::write(&outside_victim, "outside-precious\n").unwrap();

        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/victim.txt"), "repo-victim\n").unwrap();

        let mut wave = WorktreeWave::begin(&repo, &state_dir, "main", "sym-del").unwrap();
        let checkpoint_id = wave.checkpoint().id.clone();
        let (wt1_id, wt1_path) = wave.prepare_step("w1").unwrap();
        let (wt2_id, wt2_path) = wave.prepare_step("w2").unwrap();

        // w1 replaces sub/ with a symlink pointing outside repo_root.
        std::fs::remove_dir_all(wt1_path.join("sub")).unwrap();
        symlink(&outside_dir, wt1_path.join("sub")).unwrap();

        // w2 deletes sub/victim.txt.
        std::fs::remove_file(wt2_path.join("sub/victim.txt")).unwrap();

        wave.integrate("w1", &wt1_id).unwrap();
        assert!(std::fs::symlink_metadata(repo.join("sub"))
            .unwrap()
            .file_type()
            .is_symlink());

        let err = wave.integrate("w2", &wt2_id).unwrap_err();
        assert!(err.contains("sub/victim.txt"), "{err}");
        assert!(err.contains("sub"), "{err}");
        assert!(err.contains("step w1"), "{err}");
        assert!(err.contains(&wt2_path.display().to_string()), "{err}");
        assert!(err.contains(&checkpoint_id), "{err}");

        // Outside file MUST NEVER be deleted.
        assert_eq!(
            std::fs::read_to_string(&outside_victim).unwrap(),
            "outside-precious\n"
        );

        // Direct defense-in-depth checks on symlink ancestors.
        let rm_err = remove_repo_file_and_prune(&repo, "sub/victim.txt").unwrap_err();
        assert!(
            matches!(rm_err, RuntimeError::Integrity(_)),
            "expected Integrity error, got: {rm_err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_victim).unwrap(),
            "outside-precious\n"
        );

        let co_err =
            checkout_paths_from_tree(&repo, &wave.base_tree_oid, &["sub/victim.txt".to_string()])
                .unwrap_err();
        assert!(
            matches!(co_err, RuntimeError::Integrity(_)),
            "expected Integrity error on checkout, got: {co_err:?}"
        );

        wave.rollback().unwrap();
        wave.finish();

        // Rollback restores real directory sub/ and sub/victim.txt without touching outside_dir.
        assert!(!std::fs::symlink_metadata(repo.join("sub"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(repo.join("sub/victim.txt")).unwrap(),
            "repo-victim\n"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_victim).unwrap(),
            "outside-precious\n"
        );
        assert!(!wt1_path.exists());
        assert!(wt2_path.is_dir());
        assert_eq!(wave.preserved_worktrees(), vec![wt2_path.clone()]);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&outside_dir);
    }

    #[test]
    fn worktree_wave_rejects_file_replacement_vs_deleted_child_without_enotdir() {
        let repo = init_temp_repo("wave-file-vs-del");
        let state_dir = crate::test_support::temp_dir("wave-file-vs-del-state");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/victim.txt"), "repo-victim\n").unwrap();

        let mut wave = WorktreeWave::begin(&repo, &state_dir, "main", "file-del").unwrap();
        let checkpoint_id = wave.checkpoint().id.clone();
        let (wt1_id, wt1_path) = wave.prepare_step("w1").unwrap();
        let (wt2_id, wt2_path) = wave.prepare_step("w2").unwrap();

        // w1 replaces directory sub/ with regular file sub.
        std::fs::remove_dir_all(wt1_path.join("sub")).unwrap();
        std::fs::write(wt1_path.join("sub"), "regular-file\n").unwrap();

        // w2 deletes sub/victim.txt.
        std::fs::remove_file(wt2_path.join("sub/victim.txt")).unwrap();

        wave.integrate("w1", &wt1_id).unwrap();
        assert!(repo.join("sub").is_file());

        let err = wave.integrate("w2", &wt2_id).unwrap_err();
        assert!(err.contains("sub/victim.txt"), "{err}");
        assert!(err.contains("sub"), "{err}");
        assert!(err.contains("step w1"), "{err}");
        assert!(err.contains(&wt2_path.display().to_string()), "{err}");
        assert!(err.contains(&checkpoint_id), "{err}");

        // Direct defense-in-depth check: non-dir ancestor stops safely without ENOTDIR or deletion.
        remove_repo_file_and_prune(&repo, "sub/victim.txt").unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("sub")).unwrap(),
            "regular-file\n"
        );

        wave.rollback().unwrap();
        wave.finish();

        assert!(repo.join("sub").is_dir());
        assert_eq!(
            std::fs::read_to_string(repo.join("sub/victim.txt")).unwrap(),
            "repo-victim\n"
        );
        assert!(!wt1_path.exists());
        assert!(wt2_path.is_dir());
        assert_eq!(wave.preserved_worktrees(), vec![wt2_path.clone()]);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn worktree_wave_materializes_empty_base_rel_subdir_safely() {
        let repo = init_temp_repo("wave-empty-subdir");
        let state_dir = crate::test_support::temp_dir("wave-empty-subdir-state");
        let empty_subdir = repo.join("packages/empty_pkg");
        std::fs::create_dir_all(&empty_subdir).unwrap();

        let mut wave = WorktreeWave::begin(&empty_subdir, &state_dir, "main", "empty-sub").unwrap();
        let (wt_id, step_workspace) = wave.prepare_step("s1").unwrap();

        assert!(
            step_workspace.ends_with(Path::new("packages/empty_pkg")),
            "expected subdir suffix, got: {}",
            step_workspace.display()
        );
        let meta = std::fs::symlink_metadata(&step_workspace).unwrap();
        assert!(meta.is_dir(), "materialized subdir must be a directory");
        assert!(
            !meta.file_type().is_symlink(),
            "materialized subdir must not be a symlink"
        );
        let parent_meta = std::fs::symlink_metadata(step_workspace.parent().unwrap()).unwrap();
        assert!(parent_meta.is_dir());
        assert!(!parent_meta.file_type().is_symlink());

        // Writing a file inside the materialized subdir integrates cleanly into repo_root.
        std::fs::write(step_workspace.join("created.txt"), "from-subdir\n").unwrap();
        wave.integrate("s1", &wt_id).unwrap();
        wave.finish();

        assert_eq!(
            std::fs::read_to_string(empty_subdir.join("created.txt")).unwrap(),
            "from-subdir\n"
        );
        assert_eq!(list_worktrees(&repo).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[cfg(unix)]
    #[test]
    fn materialize_step_subdir_rejects_symlink_component() {
        use std::os::unix::fs::symlink;

        let wt_root = crate::test_support::temp_dir("materialize-symlink-wt");
        let outside = crate::test_support::temp_dir("materialize-symlink-outside");
        symlink(&outside, wt_root.join("packages")).unwrap();

        let err = materialize_step_subdir(&wt_root, Path::new("packages/empty_pkg")).unwrap_err();
        assert!(
            matches!(err, RuntimeError::Integrity(_)),
            "expected Integrity error, got: {err:?}"
        );
        assert!(!outside.join("empty_pkg").exists());

        let _ = std::fs::remove_dir_all(&wt_root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn rename_checkpoints_moves_refs_atomically_and_refuses_target_collision() {
        // Outside a git repository -> Ok(0).
        let non_git = crate::test_support::temp_dir("rename-cp-nongit");
        assert_eq!(rename_checkpoints(&non_git, "alpha", "beta").unwrap(), 0);
        let _ = std::fs::remove_dir_all(&non_git);

        let repo = init_temp_repo("rename-checkpoints");

        // No checkpoints yet -> Ok(0).
        assert_eq!(rename_checkpoints(&repo, "alpha", "beta").unwrap(), 0);

        std::fs::write(repo.join("file.txt"), "v1\n").unwrap();
        let cp1 = create_checkpoint(&repo, "alpha", "turn 1").unwrap();
        std::fs::write(repo.join("file.txt"), "v2\n").unwrap();
        let cp2 = create_checkpoint(&repo, "alpha", "turn 2").unwrap();

        // Same segment is a no-op.
        assert_eq!(rename_checkpoints(&repo, "alpha", "alpha").unwrap(), 0);
        assert_eq!(list_checkpoints(&repo, "alpha").unwrap().len(), 2);

        // Move alpha -> beta.
        assert_eq!(rename_checkpoints(&repo, "alpha", "beta").unwrap(), 2);
        assert!(list_checkpoints(&repo, "alpha").unwrap().is_empty());
        let moved = list_checkpoints(&repo, "beta").unwrap();
        assert_eq!(moved.len(), 2);
        let moved_oids: HashSet<String> = moved.iter().map(|c| c.commit_oid.clone()).collect();
        assert!(moved_oids.contains(&cp1.commit_oid));
        assert!(moved_oids.contains(&cp2.commit_oid));

        // Target collision refuses without mutating either tab's checkpoints.
        std::fs::write(repo.join("file.txt"), "v3\n").unwrap();
        let cp_gamma = create_checkpoint(&repo, "gamma", "gamma turn").unwrap();
        let err = rename_checkpoints(&repo, "beta", "gamma").unwrap_err();
        assert!(
            err.to_string().contains("already exist"),
            "unexpected collision error: {err}"
        );
        assert_eq!(list_checkpoints(&repo, "beta").unwrap().len(), 2);
        let gamma_cps = list_checkpoints(&repo, "gamma").unwrap();
        assert_eq!(gamma_cps.len(), 1);
        assert_eq!(gamma_cps[0].commit_oid, cp_gamma.commit_oid);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn restore_checkpoint_preserves_large_untracked_file_over_4mib() {
        let repo = init_temp_repo("large-untracked-restore");
        let large_path = repo.join("large_user_dataset.bin");
        let large_len = (4 * 1024 * 1024) + 128 * 1024; // 4.125 MiB > 4 MiB
        let mut payload = vec![0x5Au8; large_len];
        payload[..8].copy_from_slice(b"HEADMARK");
        payload[large_len - 8..].copy_from_slice(b"TAILMARK");
        std::fs::write(&large_path, &payload).unwrap();

        let cp1 = create_checkpoint(&repo, "main", "before edit").unwrap();

        // Restoring immediately when tree is unchanged must still preserve the large file.
        let noop_restore = restore_checkpoint(&repo, "main", Some(&cp1.id)).unwrap();
        assert_eq!(noop_restore.files_removed, 0);
        assert_eq!(
            std::fs::metadata(&large_path).unwrap().len(),
            large_len as u64
        );

        // Simulate agent editing tracked file and creating a small untracked file.
        std::fs::write(repo.join("hello.txt"), "v2-broken\n").unwrap();
        std::fs::write(repo.join("agent_small.txt"), "remove-me\n").unwrap();

        let outcome = restore_checkpoint(&repo, "main", Some(&cp1.id)).unwrap();
        assert_eq!(outcome.files_removed, 1);
        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "v1\n"
        );
        assert!(!repo.join("agent_small.txt").exists());
        assert!(
            large_path.exists(),
            "large untracked file excluded from checkpoint must never be deleted"
        );
        let preserved = std::fs::read(&large_path).unwrap();
        assert_eq!(preserved.len(), large_len);
        assert_eq!(&preserved[..8], b"HEADMARK");
        assert_eq!(&preserved[large_len - 8..], b"TAILMARK");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn restore_checkpoint_preserves_over_total_byte_and_file_count_cap_untracked_files() {
        // 1) Over the 32 MiB total untracked byte cap (9 x 3.9 MiB = 35.1 MiB).
        let repo_bytes = init_temp_repo("over-total-bytes");
        let chunk_len = 3_900 * 1024; // 3.9 MiB < 4 MiB per-file cap
        let chunk = vec![0xA5u8; chunk_len];
        for i in 0..9 {
            std::fs::write(repo_bytes.join(format!("blob_{i:02}.bin")), &chunk).unwrap();
        }
        let cp_bytes = create_checkpoint(&repo_bytes, "main", "before edit").unwrap();
        std::fs::write(repo_bytes.join("hello.txt"), "edited\n").unwrap();
        let outcome_bytes = restore_checkpoint(&repo_bytes, "main", Some(&cp_bytes.id)).unwrap();
        assert_eq!(outcome_bytes.files_removed, 0);
        for i in 0..9 {
            let p = repo_bytes.join(format!("blob_{i:02}.bin"));
            assert!(
                p.exists(),
                "over-total-cap file {} must not be deleted by restore_checkpoint",
                p.display()
            );
            assert_eq!(std::fs::metadata(&p).unwrap().len(), chunk_len as u64);
        }
        let _ = std::fs::remove_dir_all(&repo_bytes);

        // 2) Over the 1,000 untracked file count cap (1,005 untracked files).
        let repo_count = init_temp_repo("over-file-count");
        std::fs::create_dir_all(repo_count.join("many")).unwrap();
        for i in 0..1_005 {
            std::fs::write(
                repo_count.join(format!("many/f_{i:04}.txt")),
                format!("item-{i}\n"),
            )
            .unwrap();
        }
        let cp_count = create_checkpoint(&repo_count, "main", "before edit").unwrap();
        std::fs::write(repo_count.join("hello.txt"), "edited\n").unwrap();
        let outcome_count = restore_checkpoint(&repo_count, "main", Some(&cp_count.id)).unwrap();
        assert_eq!(outcome_count.files_removed, 0);
        for i in 1_000..1_005 {
            let p = repo_count.join(format!("many/f_{i:04}.txt"));
            assert!(
                p.exists(),
                "over-1000-cap file {} must not be deleted by restore_checkpoint",
                p.display()
            );
            assert_eq!(std::fs::read_to_string(&p).unwrap(), format!("item-{i}\n"));
        }
        let _ = std::fs::remove_dir_all(&repo_count);
    }

    #[test]
    fn restore_checkpoint_refuses_to_overwrite_excluded_large_untracked_file_at_target_path() {
        let repo = init_temp_repo("large-overwrite-guard");
        let data_path = repo.join("data.bin");
        std::fs::write(&data_path, b"small-v1").unwrap();
        let cp1 = create_checkpoint(&repo, "main", "small untracked data").unwrap();

        // Replace data.bin with an over-4 MiB untracked file not captured in pre-undo.
        let large_len = (4 * 1024 * 1024) + 64 * 1024;
        std::fs::write(&data_path, vec![0x33u8; large_len]).unwrap();

        let err = restore_checkpoint(&repo, "main", Some(&cp1.id)).unwrap_err();
        assert!(
            matches!(err, RuntimeError::Integrity(_)),
            "expected Integrity error, got: {err:?}"
        );
        assert_eq!(
            std::fs::metadata(&data_path).unwrap().len(),
            large_len as u64,
            "large untracked file must not be overwritten"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn restore_checkpoint_rejects_symlink_ancestor_on_remove_and_checkout() {
        use std::os::unix::fs::symlink;

        // Part A: symlink ancestor on removal (tracked file deleted in checkpoint,
        // parent replaced by symlink pointing outside repo).
        let repo = init_temp_repo("restore-symlink-rm");
        let outside = crate::test_support::temp_dir("restore-symlink-rm-outside");
        let outside_victim = outside.join("victim.txt");
        std::fs::write(&outside_victim, "outside-precious\n").unwrap();

        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/victim.txt"), "repo-tracked\n").unwrap();
        let add = Command::new("git")
            .args(["add", "sub/victim.txt"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(add.success());
        let commit = Command::new("git")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .args(["commit", "-q", "-m", "track sub/victim.txt"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(commit.success());

        // Checkpoint where sub/victim.txt is deleted in working tree (still in .git/index).
        std::fs::remove_dir_all(repo.join("sub")).unwrap();
        let cp_deleted = create_checkpoint(&repo, "main", "after delete").unwrap();

        // Replace sub with a symlink pointing outside the repo.
        symlink(&outside, repo.join("sub")).unwrap();

        let err = restore_checkpoint(&repo, "main", Some(&cp_deleted.id)).unwrap_err();
        assert!(
            matches!(err, RuntimeError::Integrity(_)),
            "expected Integrity error on symlink ancestor removal, got: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_victim).unwrap(),
            "outside-precious\n",
            "outside file must never be deleted through symlink ancestor"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&outside);

        // Part B: symlink ancestor on checkout (ignored symlink dir left in place while
        // target checkpoint wants to write a child underneath it).
        let repo2 = init_temp_repo("restore-symlink-co");
        let outside2 = crate::test_support::temp_dir("restore-symlink-co-outside");
        let outside_target = outside2.join("file.txt");
        std::fs::write(&outside_target, "outside-original\n").unwrap();

        std::fs::create_dir_all(repo2.join("dir")).unwrap();
        std::fs::write(repo2.join("dir/file.txt"), "repo-v1\n").unwrap();
        let cp_with_dir = create_checkpoint(&repo2, "main", "has dir/file.txt").unwrap();

        std::fs::write(repo2.join(".gitignore"), "ignored.tmp\ndir\n").unwrap();
        std::fs::remove_dir_all(repo2.join("dir")).unwrap();
        symlink(&outside2, repo2.join("dir")).unwrap();

        let err2 = restore_checkpoint(&repo2, "main", Some(&cp_with_dir.id)).unwrap_err();
        assert!(
            matches!(err2, RuntimeError::Integrity(_)),
            "expected Integrity error on symlink ancestor checkout, got: {err2:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_target).unwrap(),
            "outside-original\n",
            "outside file must never be overwritten through symlink ancestor"
        );

        let _ = std::fs::remove_dir_all(&repo2);
        let _ = std::fs::remove_dir_all(&outside2);
    }

    #[test]
    fn worktree_wave_protects_large_untracked_files_on_integrate_and_rollback() {
        let repo = init_temp_repo("wave-large-untracked");
        let state_dir = crate::test_support::temp_dir("wave-large-untracked-state");
        let large_len = (4 * 1024 * 1024) + 128 * 1024;
        let large_payload = vec![0x7Eu8; large_len];
        let large_root = repo.join("large_user_dataset.bin");
        std::fs::write(&large_root, &large_payload).unwrap();
        std::fs::create_dir_all(repo.join("assets")).unwrap();
        let large_nested = repo.join("assets/huge.bin");
        std::fs::write(&large_nested, &large_payload).unwrap();

        let mut wave = WorktreeWave::begin(&repo, &state_dir, "main", "wave-large").unwrap();
        let (wt1_id, wt1_path) = wave.prepare_step("s1").unwrap();
        let (wt2_id, wt2_path) = wave.prepare_step("s2").unwrap();
        let (wt3_id, wt3_path) = wave.prepare_step("s3").unwrap();
        let (wt4_id, wt4_path) = wave.prepare_step("s4").unwrap();

        // s1 edits a disjoint tracked file -> integrates cleanly.
        std::fs::write(wt1_path.join("hello.txt"), "v2-from-s1\n").unwrap();
        wave.integrate("s1", &wt1_id).unwrap();
        assert_eq!(
            std::fs::metadata(&large_root).unwrap().len(),
            large_len as u64
        );

        // s2 tries to write at the exact path of the excluded 4.1 MiB file -> must conflict!
        std::fs::write(wt2_path.join("large_user_dataset.bin"), "clobber\n").unwrap();
        let err2 = wave.integrate("s2", &wt2_id).unwrap_err();
        assert!(err2.contains("large_user_dataset.bin"), "{err2}");
        assert_eq!(
            std::fs::metadata(&large_root).unwrap().len(),
            large_len as u64,
            "large untracked file must not be overwritten by WorktreeWave::integrate"
        );
        assert!(
            wt2_path.is_dir(),
            "conflicted worktree s2 must be preserved"
        );

        // s3 tries to write a file at an ancestor of nested excluded assets/huge.bin -> must conflict!
        std::fs::write(wt3_path.join("assets"), "file-clobbering-dir\n").unwrap();
        let err3 = wave.integrate("s3", &wt3_id).unwrap_err();
        assert!(err3.contains("assets"), "{err3}");
        assert_eq!(
            std::fs::metadata(&large_nested).unwrap().len(),
            large_len as u64,
            "nested large untracked file must not be overwritten by ancestor collision"
        );
        assert!(
            wt3_path.is_dir(),
            "conflicted worktree s3 must be preserved"
        );

        // s4 produces a >4 MiB untracked file inside its step worktree -> must not silently drop it!
        std::fs::write(wt4_path.join("step_large.bin"), &large_payload).unwrap();
        let err4 = wave.integrate("s4", &wt4_id).unwrap_err();
        assert!(err4.contains("step_large.bin"), "{err4}");
        assert!(
            wt4_path.join("step_large.bin").exists(),
            "worktree with excluded large output must be preserved"
        );

        // Rollback restores hello.txt while preserving both 4.1 MiB untracked files.
        wave.rollback().unwrap();
        wave.finish();

        assert_eq!(
            std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
            "v1\n"
        );
        assert_eq!(
            std::fs::metadata(&large_root).unwrap().len(),
            large_len as u64
        );
        assert_eq!(
            std::fs::metadata(&large_nested).unwrap().len(),
            large_len as u64
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn read_git_head_fast_and_dirty_summary_cover_primary_worktree_and_detached() {
        let repo = init_temp_repo("head-fast");
        let state_dir = std::env::temp_dir().join(format!(
            "morpheus-git-safety-head-fast-state-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));

        let primary = read_git_head_fast(&repo).expect("primary head");
        assert!(!primary.is_linked_worktree);
        assert!(!primary.branch.is_empty());

        let clean = summarize_git_dirty(&repo).expect("clean summary");
        assert!(!clean.is_dirty());
        assert_eq!(clean.compact_badge(), None);

        // Untracked file only -> "1 dirty"
        std::fs::write(repo.join("untracked.rs"), "fn x() {}\n").unwrap();
        let untracked_only = summarize_git_dirty(&repo).expect("untracked summary");
        assert_eq!(untracked_only.changed_files, 1);
        assert_eq!(untracked_only.compact_badge().as_deref(), Some("1 dirty"));

        // Tracked edit (+2 / -1 on hello.txt which starts as "v1\n")
        std::fs::write(repo.join("hello.txt"), "replaced\nextra\n").unwrap();
        let dirty = summarize_git_dirty(&repo).expect("dirty summary");
        assert_eq!(dirty.changed_files, 2);
        assert_eq!(dirty.added, 2);
        assert_eq!(dirty.deleted, 1);
        assert_eq!(dirty.compact_badge().as_deref(), Some("+2/-1"));

        // Linked worktree via `create_worktree`
        let wt = create_worktree(&repo, &state_dir, "wave1-wt", None).expect("worktree");
        let wt_head = read_git_head_fast(&wt.path).expect("worktree head");
        assert!(wt_head.is_linked_worktree);
        assert_eq!(wt_head.branch, "morpheus/wave1-wt");

        // Detached HEAD resolves to 7-char hex OID
        let detach = Command::new("git")
            .args(["checkout", "-q", "--detach", "HEAD"])
            .current_dir(&wt.path)
            .status()
            .unwrap();
        assert!(detach.success());
        let detached = read_git_head_fast(&wt.path).expect("detached head");
        assert!(detached.is_linked_worktree);
        assert_eq!(detached.branch.len(), 7);
        assert!(detached.branch.chars().all(|c| c.is_ascii_hexdigit()));

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_git_head_fast_rejects_fifo_without_hanging_and_strips_control_escapes() {
        // 1) Named pipe (FIFO) at `.git/HEAD` must return None promptly without blocking.
        let fifo_repo = std::env::temp_dir().join(format!(
            "morpheus-git-safety-fifo-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        std::fs::create_dir_all(fifo_repo.join(".git")).unwrap();
        let head_fifo = fifo_repo.join(".git/HEAD");
        let mkfifo = Command::new("mkfifo").arg(&head_fifo).status().unwrap();
        assert!(mkfifo.success(), "mkfifo failed");

        let start = std::time::Instant::now();
        let fifo_res = read_git_head_fast(&fifo_repo);
        assert_eq!(fifo_res, None, "FIFO .git/HEAD must return None");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "read_git_head_fast took too long on FIFO: {:?}",
            start.elapsed()
        );
        let _ = std::fs::remove_dir_all(&fifo_repo);

        // 2) Crafted `.git/HEAD` with OSC/BEL terminal escape sequence must never return control chars.
        let esc_repo = std::env::temp_dir().join(format!(
            "morpheus-git-safety-esc-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        std::fs::create_dir_all(esc_repo.join(".git")).unwrap();
        std::fs::write(
            esc_repo.join(".git/HEAD"),
            "ref: refs/heads/main\x1b]52;c;evil\x07\n",
        )
        .unwrap();
        let esc_res = read_git_head_fast(&esc_repo);
        if let Some(head) = &esc_res {
            assert!(
                !head.branch.chars().any(char::is_control),
                "branch must never contain control characters: {:?}",
                head.branch
            );
        }
        assert_eq!(
            esc_res, None,
            "HEAD containing terminal escape sequences must be rejected"
        );
        let _ = std::fs::remove_dir_all(&esc_repo);
    }
}
