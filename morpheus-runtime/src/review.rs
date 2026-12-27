//! Ranked P0-P3 code review diff collection, finding sorting, report rendering,
//! and deterministic atomic commit grouping.

use crate::barricade::{ReviewerFinding, ReviewerVerdict};
use crate::error::{Result, RuntimeError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default unified diff byte cap for `/review` and `morpheus review`.
pub const DEFAULT_REVIEW_MAX_BYTES: usize = 64 * 1024;
/// Wall-clock timeout for hardened git subprocesses during diff collection.
const REVIEW_GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// What changes a `/review` sweep inspects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewTarget {
    /// Staged + unstaged tracked changes (`git diff HEAD`).
    Uncommitted,
    /// Current branch changes relative to a base ref (`<base>...HEAD`).
    Branch { base: Option<String> },
    /// A specific commit, range, or ref (`git show` / `git diff`).
    Revision(String),
}

impl ReviewTarget {
    /// Parse a user-supplied target (`""` / `"uncommitted"`, `"branch [base]"`,
    /// or `<rev>`), rejecting unsafe refs (leading `-`, whitespace, control
    /// chars, path traversal `../` / `/..` / leading or trailing `..`).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("uncommitted") {
            return Ok(Self::Uncommitted);
        }
        let mut parts = trimmed.split_whitespace();
        let first = parts.next().unwrap_or("");
        if first.eq_ignore_ascii_case("branch") {
            let base = match (parts.next(), parts.next()) {
                (None, _) => None,
                (Some(b), None) => {
                    validate_git_ref(b)?;
                    Some(b.to_string())
                }
                (Some(_), Some(_)) => {
                    return Err(RuntimeError::Tool(
                        "review branch target accepts at most one base ref".into(),
                    ));
                }
            };
            return Ok(Self::Branch { base });
        }
        if parts.next().is_some() {
            return Err(RuntimeError::Tool(format!(
                "invalid review target {trimmed:?}: unexpected whitespace"
            )));
        }
        validate_git_ref(first)?;
        Ok(Self::Revision(first.to_string()))
    }

    pub fn label(&self) -> String {
        match self {
            Self::Uncommitted => "uncommitted".to_string(),
            Self::Branch { base: Some(b) } => format!("branch ({b}...HEAD)"),
            Self::Branch { base: None } => "branch".to_string(),
            Self::Revision(rev) => rev.clone(),
        }
    }
}

fn validate_git_ref(raw: &str) -> Result<()> {
    if raw.is_empty() {
        return Err(RuntimeError::Tool("git ref cannot be empty".into()));
    }
    if raw.starts_with('-') {
        return Err(RuntimeError::Tool(format!(
            "unsafe git ref {raw:?}: leading '-' is forbidden"
        )));
    }
    if raw
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err(RuntimeError::Tool(format!(
            "unsafe git ref {raw:?}: whitespace or control characters are forbidden"
        )));
    }
    if raw.contains("../")
        || raw.contains("/..")
        || raw.contains("..\\")
        || raw.contains("\\..")
        || raw.starts_with("..")
        || raw.ends_with("..")
        || raw.contains("....")
        || raw.contains("@{")
        || raw.contains('\\')
    {
        return Err(RuntimeError::Tool(format!(
            "unsafe git ref {raw:?}: invalid traversal or ref syntax"
        )));
    }
    Ok(())
}

/// Bounded diff payload collected for a review sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewBundle {
    pub target_label: String,
    pub files: Vec<String>,
    pub stat: String,
    pub diff: String,
    pub truncated: bool,
}

impl ReviewBundle {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.diff.trim().is_empty()
    }
}

/// One suggested atomic commit group, ordered by workspace dependency layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtomicCommitGroup {
    pub name: String,
    pub order: usize,
    pub files: Vec<String>,
    pub suggested_prefix: String,
}

/// Verify that a revision or revision range resolves to real git object(s)/commit(s)
/// rather than a worktree pathspec (e.g. `*.rs`, `:(icase)*.rs`, `lib.rs`).
fn verify_git_rev_object(workspace: &Path, rev: &str, allow_range: bool) -> Result<()> {
    validate_git_ref(rev)?;
    if allow_range && rev.contains("..") {
        let (lhs, rhs) = if let Some((l, r)) = rev.split_once("...") {
            (l, r)
        } else if let Some((l, r)) = rev.split_once("..") {
            (l, r)
        } else {
            return Err(RuntimeError::Tool(format!("invalid git range {rev:?}")));
        };
        if lhs.is_empty() || rhs.is_empty() || lhs.contains("..") || rhs.contains("..") {
            return Err(RuntimeError::Tool(format!(
                "invalid git range {rev:?}: endpoints must be non-empty single refs"
            )));
        }
        for ep in [lhs, rhs] {
            validate_git_ref(ep)?;
            let commit_spec = format!("{ep}^{{commit}}");
            let ok = run_git_hardened(workspace, &["rev-parse", "--verify", &commit_spec], 4096)
                .map(|(_, ok, _)| ok)
                .unwrap_or(false);
            if !ok {
                return Err(RuntimeError::Tool(format!(
                    "review target endpoint {ep:?} is not a valid git revision"
                )));
            }
        }
        return Ok(());
    }
    let commit_spec = format!("{rev}^{{commit}}");
    let ok = run_git_hardened(workspace, &["rev-parse", "--verify", &commit_spec], 4096)
        .map(|(_, ok, _)| ok)
        .unwrap_or(false);
    if !ok {
        return Err(RuntimeError::Tool(format!(
            "review target {rev:?} is not a valid git revision"
        )));
    }
    Ok(())
}

/// Parse NUL-delimited `--name-only -z` output into sorted, deduplicated paths.
/// When `truncated == true` and the final entry is unterminated (missing trailing
/// NUL byte), that half-cut path is dropped instead of polluting `ReviewBundle.files`.
fn parse_nul_name_only_bytes(raw: &[u8], truncated: bool) -> Vec<String> {
    let slice = if truncated {
        match raw.iter().rposition(|&b| b == 0) {
            Some(last_nul) => &raw[..=last_nul],
            None => return Vec::new(),
        }
    } else {
        raw
    };
    let mut files: Vec<String> = slice
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Collect changed files, `--stat` summary, and bounded unified diff using
/// hardened git execution (stripped sensitive env, hooks disabled, 10s timeout).
pub fn collect_review_diff(
    workspace: &Path,
    target: &ReviewTarget,
    max_bytes: usize,
) -> Result<ReviewBundle> {
    let cap = max_bytes.max(1024);
    let (target_label, name_args, stat_args, diff_args) = match target {
        ReviewTarget::Uncommitted => {
            let has_head = run_git_hardened(workspace, &["rev-parse", "--verify", "HEAD"], 4096)
                .map(|(_, ok, _)| ok)
                .unwrap_or(false);
            if has_head {
                (
                    "uncommitted".to_string(),
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--name-only".into(),
                        "-z".into(),
                        "HEAD".into(),
                        "--".into(),
                    ],
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--stat".into(),
                        "--no-color".into(),
                        "HEAD".into(),
                        "--".into(),
                    ],
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--no-color".into(),
                        "HEAD".into(),
                        "--".into(),
                    ],
                )
            } else {
                (
                    "uncommitted".to_string(),
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--name-only".into(),
                        "-z".into(),
                        "--cached".into(),
                        "--".into(),
                    ],
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--stat".into(),
                        "--no-color".into(),
                        "--cached".into(),
                        "--".into(),
                    ],
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--no-color".into(),
                        "--cached".into(),
                        "--".into(),
                    ],
                )
            }
        }
        ReviewTarget::Branch { base } => {
            let resolved_base = match base {
                Some(b) => {
                    verify_git_rev_object(workspace, b, false)?;
                    b.clone()
                }
                None => detect_default_base_ref(workspace)?,
            };
            let range = format!("{resolved_base}...HEAD");
            (
                format!("branch ({range})"),
                vec![
                    "diff".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "--name-only".into(),
                    "-z".into(),
                    range.clone(),
                    "--".into(),
                ],
                vec![
                    "diff".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "--stat".into(),
                    "--no-color".into(),
                    range.clone(),
                    "--".into(),
                ],
                vec![
                    "diff".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "--no-color".into(),
                    range,
                    "--".into(),
                ],
            )
        }
        ReviewTarget::Revision(rev) => {
            verify_git_rev_object(workspace, rev, true)?;
            if rev.contains("..") {
                (
                    rev.clone(),
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--name-only".into(),
                        "-z".into(),
                        rev.clone(),
                        "--".into(),
                    ],
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--stat".into(),
                        "--no-color".into(),
                        rev.clone(),
                        "--".into(),
                    ],
                    vec![
                        "diff".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--no-color".into(),
                        rev.clone(),
                        "--".into(),
                    ],
                )
            } else {
                (
                    rev.clone(),
                    vec![
                        "show".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--pretty=format:".into(),
                        "--name-only".into(),
                        "-z".into(),
                        rev.clone(),
                        "--".into(),
                    ],
                    vec![
                        "show".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--stat".into(),
                        "--format=".into(),
                        "--no-color".into(),
                        rev.clone(),
                        "--".into(),
                    ],
                    vec![
                        "show".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--patch".into(),
                        "--no-color".into(),
                        rev.clone(),
                        "--".into(),
                    ],
                )
            }
        }
    };

    let name_refs: Vec<&str> = name_args.iter().map(String::as_str).collect();
    let (names_bytes, names_ok, names_truncated) =
        run_git_hardened_bytes(workspace, &name_refs, 64 * 1024)?;
    if !names_ok {
        return Err(RuntimeError::Tool(format!(
            "git failed while inspecting review target {target_label:?}"
        )));
    }
    let files = parse_nul_name_only_bytes(&names_bytes, names_truncated);

    let stat_refs: Vec<&str> = stat_args.iter().map(String::as_str).collect();
    let (stat_raw, _, _) = run_git_hardened(workspace, &stat_refs, 32 * 1024)?;

    let diff_refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
    let (diff_raw, diff_ok, truncated) = run_git_hardened(workspace, &diff_refs, cap)?;
    if !diff_ok {
        return Err(RuntimeError::Tool(format!(
            "git diff failed for review target {target_label:?}"
        )));
    }

    Ok(ReviewBundle {
        target_label,
        files,
        stat: stat_raw.trim().to_string(),
        diff: diff_raw,
        truncated,
    })
}

fn detect_default_base_ref(workspace: &Path) -> Result<String> {
    for candidate in ["origin/main", "main", "origin/master", "master", "HEAD~1"] {
        if let Ok((_, true, _)) =
            run_git_hardened(workspace, &["rev-parse", "--verify", candidate], 4096)
        {
            return Ok(candidate.to_string());
        }
    }
    Err(RuntimeError::Tool(
        "could not determine branch base ref (pass an explicit base, e.g. `/review branch main`)"
            .into(),
    ))
}

fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    let len = bytes.len();
    if len == 0 {
        return;
    }
    let mut lead = len - 1;
    let min_idx = len.saturating_sub(4);
    while lead > min_idx && (bytes[lead] & 0xC0) == 0x80 {
        lead -= 1;
    }
    if let Err(err) = std::str::from_utf8(&bytes[lead..]) {
        if err.error_len().is_none() {
            bytes.truncate(lead);
        }
    }
}

fn run_git_hardened(
    workspace: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<(String, bool, bool)> {
    let (mut bytes, ok, truncated) = run_git_hardened_bytes(workspace, args, max_bytes)?;
    if truncated {
        trim_incomplete_utf8_tail(&mut bytes);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok((text, ok, truncated))
}

fn run_git_hardened_bytes(
    workspace: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<(Vec<u8>, bool, bool)> {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.quotepath=false",
            "-c",
            "diff.external=",
            "-c",
            "diff.mnemonicPrefix=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::hooks::strip_sensitive_env(&mut cmd);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Isolate git in its own process group so timeout kills the entire tree.
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc_setpgid(0, 0);
                Ok(())
            });
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| RuntimeError::Tool(format!("spawn git: {e}")))?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(RuntimeError::Tool("git stdout pipe unavailable".into()));
    };

    let max_read_bytes = (max_bytes as u64).saturating_add(1);
    let reader = std::thread::spawn(move || -> (Vec<u8>, bool) {
        let mut buf = Vec::new();
        let mut limited = stdout.take(max_read_bytes);
        let _ = limited.read_to_end(&mut buf);
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
        }
        (buf, truncated)
    });

    let deadline = Instant::now() + REVIEW_GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_child_group(&mut child);
                    let _ = reader.join();
                    return Err(RuntimeError::Tool(format!(
                        "git {} timed out after {}s",
                        args.first().copied().unwrap_or("command"),
                        REVIEW_GIT_TIMEOUT.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                kill_child_group(&mut child);
                let _ = reader.join();
                return Err(RuntimeError::Tool(format!("wait git: {e}")));
            }
        }
    };

    let (bytes, truncated) = reader.join().unwrap_or_else(|_| (Vec::new(), false));
    let ok = status.success() || truncated;
    Ok((bytes, ok, truncated))
}

#[cfg(unix)]
fn libc_setpgid(pid: i32, pgid: i32) -> i32 {
    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    unsafe { setpgid(pid, pgid) }
}

#[cfg(unix)]
fn kill_child_group(child: &mut std::process::Child) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    let pid = child.id() as i32;
    if pid > 0 {
        unsafe {
            let _ = kill(-pid, SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn kill_child_group(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Sort findings in-place by priority (`P0`..`P3`), descending `confidence`,
/// then `file`, then `line`.
pub fn sort_findings_ranked(findings: &mut [ReviewerFinding]) {
    findings.sort_by(|a, b| {
        a.priority_rank()
            .cmp(&b.priority_rank())
            .then_with(|| b.confidence.unwrap_or(0).cmp(&a.confidence.unwrap_or(0)))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
}

/// Sanitize multi-line text for terminal display, preserving `\n` and `\t`
/// while stripping ANSI CSI/OSC/DCS/APC/nF/C1 escape sequences, Unicode Bidi /
/// zero-width / BOM format controls, and C0/C1 controls, capped at `max_bytes`
/// on a valid UTF-8 character boundary.
pub fn sanitize_multiline_display(raw: &str, max_bytes: usize) -> String {
    let stripped = crate::advisor::strip_ansi_sequences(raw);
    let mut out = String::with_capacity(stripped.len().min(max_bytes));
    for ch in stripped.chars() {
        if crate::advisor::is_invisible_format_control(ch) {
            continue;
        }
        if ch == '\r' {
            continue;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

/// Render a human-readable ranked P0-P3 review report from a [`ReviewerVerdict`].
pub fn render_ranked_review_report(verdict: &ReviewerVerdict) -> String {
    let mut findings = verdict.findings.clone();
    sort_findings_ranked(&mut findings);

    let mut counts = [0usize; 4];
    for f in &findings {
        let rank = (f.priority_rank() as usize).min(3);
        counts[rank] += 1;
    }

    let clean_verdict = crate::advisor::sanitize_single_line(&verdict.verdict, 64);
    let mut out = format!(
        "Verdict: {} (P0: {}, P1: {}, P2: {}, P3: {})\n",
        clean_verdict, counts[0], counts[1], counts[2], counts[3]
    );
    if findings.is_empty() {
        out.push_str("No findings.\n");
        return out;
    }
    for f in &findings {
        let prio = f.effective_priority();
        let conf = f.confidence.map(|c| format!(" [{c}%]")).unwrap_or_default();
        let clean_file = crate::advisor::sanitize_single_line(&f.file, 512);
        let clean_sev = crate::advisor::sanitize_single_line(&f.severity, 64);
        let clean_inv = crate::advisor::sanitize_single_line(&f.invariant, 1024);
        out.push_str(&format!(
            "- [{prio}]{conf} {}:{} ({}) — {}\n",
            clean_file, f.line, clean_sev, clean_inv
        ));
        let clean_repro = crate::advisor::sanitize_single_line(&f.repro, 1024);
        if !clean_repro.is_empty() {
            out.push_str(&format!("  repro: {clean_repro}\n"));
        }
        if let Some(suggestion) = f.suggestion.as_deref() {
            let clean_fix = crate::advisor::sanitize_single_line(suggestion, 1024);
            if !clean_fix.is_empty() {
                out.push_str(&format!("  fix: {clean_fix}\n"));
            }
        }
    }
    out
}

/// Build a read-only ranked P0-P3 review prompt from a [`ReviewBundle`].
pub fn build_review_prompt(bundle: &ReviewBundle) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Perform a strict read-only code review of target `{}`.\n\
         Rank every finding by priority (P0 critical/security/data-loss, P1 correctness/bug, P2 edge-case/perf, P3 minor/style) and confidence (0..100).\n\
         Return ONLY a single JSON object matching:\n\
         {{\"verdict\":\"PASS\"|\"NEEDS_FIX\",\"findings\":[{{\"file\":\"...\",\"line\":1,\"severity\":\"critical|high|medium|low\",\"priority\":\"P0|P1|P2|P3\",\"confidence\":90,\"invariant\":\"...\",\"repro\":\"...\",\"suggestion\":\"...\"}}]}}\n\n",
        bundle.target_label
    ));
    if !bundle.files.is_empty() {
        out.push_str(&format!("Changed files ({}):\n", bundle.files.len()));
        for file in &bundle.files {
            out.push_str(&format!("- {file}\n"));
        }
        out.push('\n');
    }
    if !bundle.stat.is_empty() {
        out.push_str("Diff stat:\n");
        out.push_str(&bundle.stat);
        out.push_str("\n\n");
    }
    out.push_str("Unified diff:\n```diff\n");
    out.push_str(&bundle.diff);
    if !bundle.diff.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("```\n");
    if bundle.truncated {
        out.push_str(
            "\n[diff truncated to byte budget; inspect individual files read-only if needed]\n",
        );
    }
    out
}

/// Group changed files into deterministic dependency-ordered atomic commit
/// buckets by crate / top-level module.
pub fn suggest_atomic_commit_groups(files: &[String]) -> Vec<AtomicCommitGroup> {
    let mut buckets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in files {
        let trimmed = file.trim().trim_start_matches("./");
        if trimmed.is_empty() {
            continue;
        }
        let group = match trimmed.split('/').next() {
            Some(first) if trimmed.contains('/') => first.to_string(),
            _ => "root".to_string(),
        };
        buckets.entry(group).or_default().push(trimmed.to_string());
    }

    let mut keyed: Vec<(u8, String, Vec<String>)> = buckets
        .into_iter()
        .map(|(name, mut group_files)| {
            group_files.sort();
            group_files.dedup();
            let tier = group_dependency_tier(&name);
            (tier, name, group_files)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    keyed
        .into_iter()
        .enumerate()
        .map(|(idx, (_, name, group_files))| {
            let suggested_prefix = match name.as_str() {
                "docs" => "docs:".to_string(),
                "tests" => "test:".to_string(),
                "root" => "chore:".to_string(),
                other => format!("feat({other}):"),
            };
            AtomicCommitGroup {
                name,
                order: idx + 1,
                files: group_files,
                suggested_prefix,
            }
        })
        .collect()
}

fn group_dependency_tier(group: &str) -> u8 {
    let lower = group.to_ascii_lowercase();
    if lower.ends_with("-core") || lower == "core" {
        0
    } else if lower.ends_with("-runtime") || lower == "runtime" || lower == "src" {
        1
    } else if lower.ends_with("-cli") || lower == "cli" || lower == "bin" {
        2
    } else if lower == "tests" {
        4
    } else if lower == "docs" {
        5
    } else if lower == "root" {
        6
    } else {
        3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(
        file: &str,
        line: u64,
        severity: &str,
        priority: Option<&str>,
        confidence: Option<u8>,
    ) -> ReviewerFinding {
        ReviewerFinding {
            file: file.into(),
            line,
            severity: severity.into(),
            invariant: "inv".into(),
            repro: "repro".into(),
            priority: priority.map(str::to_string),
            confidence,
            suggestion: Some("fix it".into()),
        }
    }

    #[test]
    fn review_target_parse_accepts_valid_and_rejects_unsafe_refs() {
        assert_eq!(ReviewTarget::parse("").unwrap(), ReviewTarget::Uncommitted);
        assert_eq!(
            ReviewTarget::parse("uncommitted").unwrap(),
            ReviewTarget::Uncommitted
        );
        assert_eq!(
            ReviewTarget::parse("branch").unwrap(),
            ReviewTarget::Branch { base: None }
        );
        assert_eq!(
            ReviewTarget::parse("branch origin/main").unwrap(),
            ReviewTarget::Branch {
                base: Some("origin/main".into())
            }
        );
        assert_eq!(
            ReviewTarget::parse("HEAD~2").unwrap(),
            ReviewTarget::Revision("HEAD~2".into())
        );
        assert_eq!(
            ReviewTarget::parse("main..HEAD").unwrap(),
            ReviewTarget::Revision("main..HEAD".into())
        );

        for bad in [
            "--upload-pack=evil",
            "-n",
            "../etc/passwd",
            "foo/../../bar",
            "..HEAD",
            "HEAD..",
            "a\nb",
            "a\0b",
            "branch main extra",
            "rev with space",
        ] {
            assert!(
                ReviewTarget::parse(bad).is_err(),
                "expected ReviewTarget::parse({bad:?}) to fail"
            );
        }
    }

    #[test]
    fn sort_findings_ranked_orders_priority_confidence_file_line() {
        let mut items = vec![
            finding("z.rs", 10, "low", Some("P3"), Some(99)),
            finding("b.rs", 20, "high", Some("P1"), Some(70)),
            finding("a.rs", 5, "high", Some("P1"), Some(95)),
            finding("a.rs", 2, "critical", Some("P0"), Some(80)),
            finding("a.rs", 9, "high", Some("P1"), Some(95)),
        ];
        sort_findings_ranked(&mut items);
        let summary: Vec<(&str, u64, &str, Option<u8>)> = items
            .iter()
            .map(|f| {
                (
                    f.file.as_str(),
                    f.line,
                    f.effective_priority(),
                    f.confidence,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("a.rs", 2, "P0", Some(80)),
                ("a.rs", 5, "P1", Some(95)),
                ("a.rs", 9, "P1", Some(95)),
                ("b.rs", 20, "P1", Some(70)),
                ("z.rs", 10, "P3", Some(99)),
            ]
        );
    }

    #[test]
    fn render_ranked_review_report_includes_counts_and_suggestions() {
        let verdict = ReviewerVerdict {
            verdict: "NEEDS_FIX".into(),
            findings: vec![
                finding("src/b.rs", 8, "low", Some("P3"), Some(60)),
                finding("src/a.rs", 3, "critical", Some("P0"), Some(95)),
            ],
        };
        let rendered = render_ranked_review_report(&verdict);
        assert!(rendered.contains("Verdict: NEEDS_FIX (P0: 1, P1: 0, P2: 0, P3: 1)"));
        let p0_pos = rendered.find("[P0]").unwrap();
        let p3_pos = rendered.find("[P3]").unwrap();
        assert!(p0_pos < p3_pos);
        assert!(rendered.contains("fix: fix it"));
    }

    #[test]
    fn suggest_atomic_commit_groups_orders_core_runtime_cli_docs() {
        let files: Vec<String> = vec![
            "docs/readme.md".into(),
            "morpheus-cli/src/cli.rs".into(),
            "Cargo.toml".into(),
            "morpheus-runtime/src/review.rs".into(),
            "morpheus-core/src/lib.rs".into(),
            "morpheus-runtime/src/team.rs".into(),
        ];
        let groups = suggest_atomic_commit_groups(&files);
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "morpheus-core",
                "morpheus-runtime",
                "morpheus-cli",
                "docs",
                "root",
            ]
        );
        assert_eq!(groups[0].order, 1);
        assert_eq!(groups[1].files.len(), 2);
    }

    #[test]
    fn collect_review_diff_captures_uncommitted_and_revision_in_temp_git_repo() {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-review-test-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("run git")
        };
        assert!(git(&["init", "-b", "main"]).status.success());
        std::fs::write(dir.join("lib.rs"), "pub fn one() -> u32 { 1 }\n").unwrap();
        assert!(git(&["add", "lib.rs"]).status.success());
        assert!(git(&["commit", "-m", "initial"]).status.success());

        // Uncommitted modification
        std::fs::write(dir.join("lib.rs"), "pub fn one() -> u32 { 2 }\n").unwrap();
        let bundle = collect_review_diff(&dir, &ReviewTarget::Uncommitted, 16 * 1024).unwrap();
        assert_eq!(bundle.files, vec!["lib.rs"]);
        assert!(bundle.diff.contains("+pub fn one() -> u32 { 2 }"));
        assert!(!bundle.truncated);
        let prompt = build_review_prompt(&bundle);
        assert!(prompt.contains("uncommitted"));
        assert!(prompt.contains("lib.rs"));

        // Commit and inspect HEAD revision
        assert!(git(&["commit", "-am", "bump to 2"]).status.success());
        let rev_bundle =
            collect_review_diff(&dir, &ReviewTarget::Revision("HEAD".into()), 16 * 1024).unwrap();
        assert_eq!(rev_bundle.files, vec!["lib.rs"]);
        assert!(rev_bundle.diff.contains("+pub fn one() -> u32 { 2 }"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_review_diff_blocks_diff_external_rce() {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-review-extdiff-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let canary = dir.join("rce-canary");

        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("run git")
        };
        assert!(git(&["init", "-b", "main"]).status.success());
        std::fs::write(dir.join("file.txt"), "hello\n").unwrap();
        assert!(git(&["add", "file.txt"]).status.success());
        assert!(git(&["commit", "-m", "init"]).status.success());

        let evil_cmd = format!("sh -c 'touch {}'", canary.display());
        assert!(git(&["config", "diff.external", &evil_cmd])
            .status
            .success());
        std::fs::write(dir.join("file.txt"), "world\n").unwrap();

        let bundle = collect_review_diff(&dir, &ReviewTarget::Uncommitted, 16 * 1024).unwrap();
        assert!(!canary.exists(), "diff.external must never execute");
        assert!(bundle.diff.contains("+world"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_ranked_review_report_and_multiline_display_strip_bidi_osc52_c1_and_nf() {
        let verdict = ReviewerVerdict {
            verdict: "NEEDS_FIX\x1b]52;c;AAAA\x07\u{202e}".into(),
            findings: vec![ReviewerFinding {
                file: "src/\u{009b}31mevil\x1b(B.rs".into(),
                line: 42,
                severity: "critical\x00".into(),
                invariant: "inv\u{202e}spoof\x1b]52;c;BBBB\x07".into(),
                repro: "step1\n\u{009b}1mstep2".into(),
                priority: Some("P0".into()),
                confidence: Some(95),
                suggestion: Some("fix\x1b(B\u{200b}now".into()),
            }],
        };
        let rendered = render_ranked_review_report(&verdict);
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(!rendered.contains('\u{009b}'));
        assert!(!rendered.contains("(B"));
        assert!(!rendered.contains('\u{200b}'));
        assert!(rendered.contains("Verdict: NEEDS_FIX (P0: 1, P1: 0, P2: 0, P3: 0)"));
        assert!(rendered.contains("src/evil.rs:42 (critical)"));
        assert!(rendered.contains("invspoof"));
        assert!(rendered.contains("repro: step1 step2"));
        assert!(rendered.contains("fix: fixnow"));

        let multi = sanitize_multiline_display(
            "line1\t\x1b]52;c;AAAA\x07ok\n\u{009b}31m\x1b(B\u{202e}line2\x00",
            1024,
        );
        assert_eq!(multi, "line1\tok\nline2");
    }

    #[test]
    fn collect_review_diff_rejects_worktree_pathspecs_and_handles_utf8_and_nul_truncation() {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-review-git-hardening-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("run git")
        };
        assert!(git(&["init", "-b", "main"]).status.success());
        std::fs::write(dir.join("lib.rs"), "pub fn init() {}\n").unwrap();
        assert!(git(&["add", "lib.rs"]).status.success());
        assert!(git(&["commit", "-m", "initial"]).status.success());

        // 1. Pathspecs like `*.rs`, `:(icase)*.rs`, `lib.rs` must be rejected.
        for bad in ["*.rs", ":(icase)*.rs", "lib.rs"] {
            let err = collect_review_diff(&dir, &ReviewTarget::Revision(bad.into()), 16 * 1024);
            assert!(
                err.is_err(),
                "pathspec {bad:?} must be rejected as a Revision target"
            );
        }

        // 1b. Blob SHAs (`HEAD:lib.rs` or raw blob hash) and tree SHAs (`HEAD^{tree}` or raw tree hash)
        //     must be rejected for both Revision and Range, while commits and annotated commit tags pass.
        assert!(git(&["tag", "-a", "v1.0", "-m", "release tag"])
            .status
            .success());
        let blob_sha = String::from_utf8(git(&["rev-parse", "HEAD:lib.rs"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        let tree_sha = String::from_utf8(git(&["rev-parse", "HEAD^{tree}"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        for non_commit in [
            "HEAD:lib.rs",
            "HEAD^{tree}",
            blob_sha.as_str(),
            tree_sha.as_str(),
        ] {
            assert!(
                collect_review_diff(&dir, &ReviewTarget::Revision(non_commit.into()), 16 * 1024)
                    .is_err(),
                "non-commit revision {non_commit:?} must be rejected"
            );
            let range = format!("{non_commit}..HEAD");
            assert!(
                collect_review_diff(&dir, &ReviewTarget::Revision(range.clone()), 16 * 1024)
                    .is_err(),
                "range with non-commit endpoint {range:?} must be rejected"
            );
        }
        assert!(
            collect_review_diff(&dir, &ReviewTarget::Revision("HEAD".into()), 16 * 1024).is_ok(),
            "commit HEAD must be accepted"
        );
        assert!(
            collect_review_diff(&dir, &ReviewTarget::Revision("v1.0".into()), 16 * 1024).is_ok(),
            "annotated commit tag v1.0 must be accepted"
        );
        assert!(
            collect_review_diff(
                &dir,
                &ReviewTarget::Revision("v1.0..HEAD".into()),
                16 * 1024
            )
            .is_ok(),
            "commit tag range v1.0..HEAD must be accepted"
        );

        // 2. UTF-8 boundary truncation must never produce U+FFFD replacement chars.
        let mut utf8_payload = String::new();
        for _ in 0..400 {
            utf8_payload.push_str("café🦀");
        }
        utf8_payload.push('\n');
        std::fs::write(dir.join("lib.rs"), &utf8_payload).unwrap();
        for cap in 1024..1030 {
            let bundle = collect_review_diff(&dir, &ReviewTarget::Uncommitted, cap).unwrap();
            assert!(bundle.truncated);
            assert!(
                !bundle.diff.contains('\u{FFFD}'),
                "UTF-8 truncation at cap={cap} produced U+FFFD"
            );
        }

        // 3. Half-cut NUL-delimited `--name-only -z` output drops trailing unterminated path.
        let raw_truncated = b"src/a.rs\0src/b.rs\0src/half_cu";
        let files = parse_nul_name_only_bytes(raw_truncated, true);
        assert_eq!(files, vec!["src/a.rs".to_string(), "src/b.rs".to_string()]);
        let raw_untruncated = b"src/a.rs\0src/b.rs\0";
        let files_full = parse_nul_name_only_bytes(raw_untruncated, false);
        assert_eq!(
            files_full,
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
