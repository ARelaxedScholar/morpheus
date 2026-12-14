//! Terminal-native Git safety: per-turn lightweight checkpoints, `/undo`,
//! `/diff`, and isolated `/worktree` workspaces.
//!
//! Checkpoints use a temporary `GIT_INDEX_FILE` plus `git write-tree` and
//! `git commit-tree` pinned under `refs/morpheus/checkpoints/<tab>/<id>`.
//! That captures tracked edits, deletions, and untracked non-ignored files
//! without touching `HEAD`, `.git/index`, `git stash`, or `.gitignore`'d
//! build directories.

use crate::error::{Result, RuntimeError};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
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

fn has_head_commit(root: &Path) -> bool {
    git_cmd(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .is_ok_and(|out| out.status.success())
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

fn snapshot_working_tree(root: &Path) -> Result<String> {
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
    //    bloat `.git/objects`.
    let mut ls = git_cmd(root);
    ls.args(["ls-files", "--others", "--exclude-standard", "-z"]);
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
            if staged_paths.len() >= MAX_CHECKPOINT_UNTRACKED_FILES {
                break;
            }
            let Ok(rel_str) = std::str::from_utf8(rel_bytes) else {
                continue;
            };
            let full_path = root.join(rel_str);
            let Ok(meta) = std::fs::symlink_metadata(&full_path) else {
                continue;
            };
            if meta.is_dir() {
                continue;
            }
            let size = meta.len();
            if size > MAX_CHECKPOINT_UNTRACKED_FILE_BYTES {
                continue;
            }
            if total_bytes.saturating_add(size) > MAX_CHECKPOINT_UNTRACKED_TOTAL_BYTES {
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
                use std::io::Write;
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
    Ok(tree_oid)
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

    let current_tree = snapshot_working_tree(&root)?;
    let safety_checkpoint = if current_tree != chosen.tree_oid {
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

    let target_paths = list_tree_paths(&root, &chosen.tree_oid)?;
    let current_paths = list_working_non_ignored_paths(&root)?;

    let mut files_removed = 0usize;
    for rel in current_paths {
        if !target_paths.contains(&rel) {
            let full = root.join(&rel);
            if (full.is_file() || full.is_symlink()) && std::fs::remove_file(&full).is_ok() {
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
    }

    if !target_paths.is_empty() {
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
}
