//! Cross-harness hierarchical rules & project instruction discovery.
//!
//! Absorbs the repo-level and global user rules developers maintain across
//! coding harnesses (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursorrules`,
//! `.github/copilot-instructions.md`, `.agents/rules/*.md`,
//! `.claude/rules/*.md`, `.morpheus/rules/*.md`, plus global user rules under
//! `~/.config/morpheus/`, `~/.claude/`, and `~/.gemini/`).
//!
//! Features:
//! - Walks ancestor directories from `workspace` up to the `.git`/`.jj` repo
//!   root, strictly gated on workspace trust (`morpheus trust`).
//! - Deduplicates identical content by SHA-256 and refuses workspace symlinks
//!   escaping the repo root.
//! - Supports optional YAML frontmatter (`description`, `globs`/`paths`,
//!   `trigger: always_on | model_decision | glob`).
//! - Enforces 24 KiB per-file and 64 KiB total inline budgets with graceful
//!   1-line `[rule pointer]` demotion so over-budget, `model_decision`, and
//!   non-matching `glob` rules stay discoverable instead of disappearing.

use crate::hash::sha256_hex;
use crate::skills::{
    parse_inline_list, parse_yaml_list_block, split_frontmatter, unquote, workspace_ancestors,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Per-file byte cap when absorbing an instruction/rule file.
pub const MAX_INSTRUCTION_FILE_BYTES: usize = 24 * 1024;
/// Total inline byte cap across all absorbed instruction/rule files.
pub const MAX_TOTAL_INSTRUCTIONS_BYTES: usize = 64 * 1024;
/// Cap on demoted `[rule pointer]` lines appended after the inline budget.
const MAX_POINTER_SECTION_BYTES: usize = 8 * 1024;
/// Maximum rule files inspected inside any single `rules/` directory.
const MAX_RULE_FILES_PER_DIR: usize = 128;
/// Maximum raw bytes read from a single rule file.
const MAX_RAW_RULE_FILE_BYTES: u64 = 512 * 1024;

const CANDIDATES: &[(&str, &str)] = &[
    ("AGENTS.md", "agents"),
    ("AGENTS.local.md", "agents-local"),
    ("CLAUDE.md", "claude"),
    ("CLAUDE.local.md", "claude-local"),
    (".claude/CLAUDE.md", "claude"),
    ("GEMINI.md", "gemini"),
    (".github/copilot-instructions.md", "copilot"),
    (".cursorrules", "cursor"),
];

const WORKSPACE_RULE_DIRS: &[(&str, &str)] = &[
    (".agents/rules", "agents-rules"),
    (".claude/rules", "claude-rules"),
    (".morpheus/rules", "morpheus-rules"),
];

/// Activation policy declared in optional YAML frontmatter of a rule file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuleTrigger {
    /// Always inline this rule (subject to total prompt budget).
    #[default]
    AlwaysOn,
    /// Emit as a 1-line `[rule pointer]` so the model reads it on demand.
    ModelDecision,
    /// Inline when any `globs`/`paths` pattern matches an active path;
    /// otherwise emit as a 1-line `[rule pointer]`.
    Glob,
    /// Time-Traveling Stream Rule (TTSR): zero prompt tokens on normal turns;
    /// compiled regexes watch streamed assistant output and tool calls,
    /// rewinding and injecting the rule only when a pattern matches.
    StreamRegex,
}

/// One discovered project or global user instruction/rule file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInstruction {
    pub relative_path: String,
    pub source: &'static str,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: usize,
    pub truncated: bool,
    pub body: String,
    /// Optional 1-line description extracted from YAML frontmatter.
    pub description: Option<String>,
    /// Optional path glob filters declared via `globs` or `paths` frontmatter.
    pub globs: Vec<String>,
    /// Optional regex patterns for `RuleTrigger::StreamRegex` (TTSR) rules.
    pub stream_patterns: Vec<String>,
    /// Rule activation mode (`always_on`, `model_decision`, `glob`, or `stream_regex`).
    pub trigger: RuleTrigger,
    /// `true` for global user rules (`~/.config/morpheus`, `~/.claude`, `~/.gemini`, `~/.omp`).
    pub is_global: bool,
}

impl ProjectInstruction {
    /// Whether this rule should be inlined given `active_paths`.
    pub fn should_inline(&self, active_paths: &[&str]) -> bool {
        match self.trigger {
            RuleTrigger::AlwaysOn => true,
            RuleTrigger::ModelDecision | RuleTrigger::StreamRegex => false,
            RuleTrigger::Glob => {
                !self.globs.is_empty()
                    && active_paths
                        .iter()
                        .any(|path| self.globs.iter().any(|pattern| glob_matches(pattern, path)))
            }
        }
    }

    /// Format a compact 1-line pointer used when a rule is `model_decision`,
    /// an unmatched `glob`, or demoted due to prompt budget.
    pub fn pointer_line(&self) -> String {
        let mut desc = self
            .description
            .as_deref()
            .map(collapse_one_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_summary(&self.body, self.source));
        if self.trigger == RuleTrigger::Glob && !self.globs.is_empty() {
            let globs = self.globs.join(", ");
            desc = format!("{desc} (globs: {globs})");
        }
        let path_label = if self.is_global {
            self.path.display().to_string()
        } else {
            self.relative_path.clone()
        };
        format!("[rule pointer] {path_label} — {desc}")
    }
}

fn clamp_utf8(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (input[..end].to_string(), true)
}

fn collapse_one_line(raw: &str) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 160 {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(159).collect();
    out.push('…');
    out
}

fn fallback_summary(body: &str, source: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim().trim_start_matches('#').trim();
        if !trimmed.is_empty() && trimmed != "---" {
            return collapse_one_line(trimmed);
        }
    }
    format!("{source} rule")
}

#[derive(Default)]
struct RuleFrontmatter {
    description: Option<String>,
    globs: Vec<String>,
    stream_patterns: Vec<String>,
    trigger: Option<RuleTrigger>,
}

fn parse_rule_frontmatter(raw: &str) -> RuleFrontmatter {
    let mut out = RuleFrontmatter::default();
    let lines: Vec<&str> = raw.lines().collect();
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let Some((key, value)) = line.split_once(':') else {
            index += 1;
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "description" | "summary" => {
                if value == "|" || value == ">" || value == "|-" || value == ">-" {
                    let mut parts = Vec::new();
                    index += 1;
                    while index < lines.len() {
                        let next = lines[index];
                        if !next.trim().is_empty()
                            && !next.starts_with(' ')
                            && !next.starts_with('\t')
                        {
                            break;
                        }
                        let text = next.trim();
                        if !text.is_empty() {
                            parts.push(text);
                        }
                        index += 1;
                    }
                    let joined = parts.join(" ");
                    if !joined.is_empty() {
                        out.description = Some(joined);
                    }
                    continue;
                }
                let text = unquote(value);
                if !text.is_empty() {
                    out.description = Some(text);
                }
            }
            "globs" | "paths" => {
                if value.is_empty() {
                    let (items, next_idx) = parse_yaml_list_block(&lines, index + 1);
                    out.globs.extend(items);
                    index = next_idx;
                    continue;
                }
                out.globs.extend(parse_inline_list(value));
            }
            "pattern" | "patterns" => {
                if value.is_empty() {
                    let (items, next_idx) = parse_yaml_list_block(&lines, index + 1);
                    out.stream_patterns.extend(items);
                    index = next_idx;
                    continue;
                }
                let is_inline_yaml_list = value.starts_with('[')
                    && value.ends_with(']')
                    && (key == "patterns" || value.contains('"') || value.contains('\''));
                if is_inline_yaml_list {
                    out.stream_patterns.extend(parse_inline_list(value));
                } else {
                    let pat = unquote(value);
                    if !pat.is_empty() {
                        out.stream_patterns.push(pat);
                    }
                }
            }
            "trigger" => {
                let norm = unquote(value).to_ascii_lowercase().replace('-', "_");
                out.trigger = match norm.as_str() {
                    "always_on" | "always" => Some(RuleTrigger::AlwaysOn),
                    "model_decision" | "on_demand" | "manual" => Some(RuleTrigger::ModelDecision),
                    "glob" | "globs" | "path" | "paths" => Some(RuleTrigger::Glob),
                    "stream_regex" | "ttsr" | "stream" => Some(RuleTrigger::StreamRegex),
                    _ => None,
                };
            }
            _ => {}
        }
        index += 1;
    }
    out
}

fn normalized_dedup_hash(trimmed_raw: &str) -> String {
    let mut normalized = String::with_capacity(trimmed_raw.len());
    for (idx, line) in trimmed_raw.lines().enumerate() {
        if idx > 0 {
            normalized.push('\n');
        }
        let mut prev_hws = false;
        let trimmed_end = line.trim_end_matches([' ', '\t']);
        for ch in trimmed_end.chars() {
            if ch == ' ' || ch == '\t' {
                if !prev_hws {
                    normalized.push(' ');
                    prev_hws = true;
                }
            } else {
                normalized.push(ch);
                prev_hws = false;
            }
        }
    }
    sha256_hex(normalized.as_bytes())
}

fn load_rule_file(
    canon_file: PathBuf,
    relative_path: String,
    source: &'static str,
    is_global: bool,
    seen_hashes: &mut HashSet<String>,
) -> Option<ProjectInstruction> {
    let meta = std::fs::metadata(&canon_file).ok()?;
    if !meta.is_file() || meta.len() > MAX_RAW_RULE_FILE_BYTES {
        return None;
    }
    let raw = std::fs::read_to_string(&canon_file).ok()?;
    let trimmed_raw = raw.trim();
    if trimmed_raw.is_empty() {
        return None;
    }
    let hash = sha256_hex(trimmed_raw.as_bytes());
    let dedup_key = normalized_dedup_hash(trimmed_raw);
    if !seen_hashes.insert(dedup_key) {
        return None;
    }

    let (fm_raw, content_after) = split_frontmatter(trimmed_raw);
    let fm = fm_raw.map(parse_rule_frontmatter).unwrap_or_default();
    let default_trigger = if !fm.stream_patterns.is_empty() {
        RuleTrigger::StreamRegex
    } else if !fm.globs.is_empty() {
        RuleTrigger::Glob
    } else {
        RuleTrigger::AlwaysOn
    };
    let trigger = fm.trigger.unwrap_or(default_trigger);
    let content = if fm_raw.is_some() {
        let stripped = content_after.trim();
        if stripped.is_empty() {
            trimmed_raw
        } else {
            stripped
        }
    } else {
        trimmed_raw
    };
    let (body, truncated) = clamp_utf8(content, MAX_INSTRUCTION_FILE_BYTES);
    Some(ProjectInstruction {
        relative_path,
        source,
        path: canon_file,
        sha256: hash,
        bytes: trimmed_raw.len(),
        truncated,
        body,
        description: fm.description,
        globs: fm.globs,
        stream_patterns: fm.stream_patterns,
        trigger,
        is_global,
    })
}

fn format_workspace_rel(canon_ws: &Path, dir: &Path, rel: &str) -> String {
    if dir == canon_ws {
        return rel.to_string();
    }
    if let Ok(depth_rel) = canon_ws.strip_prefix(dir) {
        let ups = depth_rel.components().count();
        if ups > 0 {
            let mut prefix = String::new();
            for _ in 0..ups {
                prefix.push_str("../");
            }
            return format!("{prefix}{rel}");
        }
    }
    dir.join(rel).display().to_string()
}

struct MdDirSpec<'a> {
    dir: &'a Path,
    rel_prefix: &'a str,
    source: &'static str,
    canon_ws: Option<&'a Path>,
    ancestor_dir: Option<&'a Path>,
    confined_root: Option<&'a Path>,
    is_global: bool,
}

fn collect_md_dir(
    spec: &MdDirSpec<'_>,
    seen_hashes: &mut HashSet<String>,
    out: &mut Vec<ProjectInstruction>,
) {
    let Ok(canon_dir) = std::fs::canonicalize(spec.dir) else {
        return;
    };
    if let Some(root) = spec.confined_root {
        if !canon_dir.starts_with(root) {
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(&canon_dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .take(MAX_RULE_FILES_PER_DIR)
        .map(|e| e.path())
        .collect();
    paths.sort();

    for entry_path in paths {
        if entry_path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(canon_file) = std::fs::canonicalize(&entry_path) else {
            continue;
        };
        if let Some(root) = spec.confined_root {
            if !canon_file.starts_with(root) {
                continue;
            }
        }
        if !canon_file.is_file() {
            continue;
        }
        let file_name = entry_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("rule.md");
        let rel = format!("{}/{file_name}", spec.rel_prefix);
        let display_rel = match (spec.canon_ws, spec.ancestor_dir) {
            (Some(ws), Some(anc)) => format_workspace_rel(ws, anc, &rel),
            _ => rel,
        };
        if let Some(rule) = load_rule_file(
            canon_file,
            display_rel,
            spec.source,
            spec.is_global,
            seen_hashes,
        ) {
            out.push(rule);
        }
    }
}

/// Discover non-empty project instruction files walking from `workspace` up to
/// the nearest `.git`/`.jj` repository root (or only `workspace` when not in a
/// VCS repo).
///
/// Symlinks pointing outside the repository root are ignored, and files with
/// identical content (e.g., `CLAUDE.md` symlinked to `AGENTS.md`) are
/// deduplicated.
pub fn discover_project_instructions(workspace: &Path) -> Vec<ProjectInstruction> {
    let mut out = Vec::new();
    let mut seen_hashes = HashSet::new();
    discover_project_instructions_into(workspace, &mut seen_hashes, &mut out);
    out
}

fn discover_project_instructions_into(
    workspace: &Path,
    seen_hashes: &mut HashSet<String>,
    out: &mut Vec<ProjectInstruction>,
) {
    let Ok(canon_ws) = std::fs::canonicalize(workspace) else {
        return;
    };
    let ancestors = workspace_ancestors(&canon_ws);
    let canon_repo_root = ancestors
        .last()
        .cloned()
        .unwrap_or_else(|| canon_ws.clone());

    for dir in &ancestors {
        for &(rel, source) in CANDIDATES {
            let candidate = dir.join(rel);
            let Ok(canon_file) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            if !canon_file.starts_with(&canon_repo_root) || !canon_file.is_file() {
                continue;
            }
            let display_rel = format_workspace_rel(&canon_ws, dir, rel);
            if let Some(rule) = load_rule_file(canon_file, display_rel, source, false, seen_hashes)
            {
                out.push(rule);
            }
        }

        for &(rules_rel, source) in WORKSPACE_RULE_DIRS {
            collect_md_dir(
                &MdDirSpec {
                    dir: &dir.join(rules_rel),
                    rel_prefix: rules_rel,
                    source,
                    canon_ws: Some(&canon_ws),
                    ancestor_dir: Some(dir),
                    confined_root: Some(&canon_repo_root),
                    is_global: false,
                },
                seen_hashes,
                out,
            );
        }
    }
}

/// Discover global user rules from `~/.config/morpheus/AGENTS.md`,
/// `~/.config/morpheus/rules/*.md`, `~/.claude/CLAUDE.md`,
/// `~/.gemini/GEMINI.md`, and `~/.gemini/config/rules/*.md`.
pub fn discover_global_instructions(home: Option<&Path>) -> Vec<ProjectInstruction> {
    let Some(home) = home else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_hashes = HashSet::new();
    collect_global_instructions_into(home, &mut seen_hashes, &mut out);
    out
}

fn collect_global_instructions_into(
    home: &Path,
    seen_hashes: &mut HashSet<String>,
    out: &mut Vec<ProjectInstruction>,
) {
    let global_files: &[(&str, &str)] = &[
        (".config/morpheus/AGENTS.md", "global-morpheus"),
        (".claude/CLAUDE.md", "global-claude"),
        (".gemini/GEMINI.md", "global-gemini"),
        (".omp/agent/AGENTS.md", "global-omp"),
    ];
    for &(rel, source) in global_files {
        let candidate = home.join(rel);
        let Ok(canon_file) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !canon_file.is_file() {
            continue;
        }
        let display_rel = format!("~/{rel}");
        if let Some(rule) = load_rule_file(canon_file, display_rel, source, true, seen_hashes) {
            out.push(rule);
        }
    }

    let global_dirs: &[(&str, &str)] = &[
        (".config/morpheus/rules", "global-morpheus-rules"),
        (".gemini/config/rules", "global-gemini-rules"),
        (".omp/agent/rules", "global-omp-rules"),
    ];
    for &(rel, source) in global_dirs {
        let rel_prefix = format!("~/{rel}");
        collect_md_dir(
            &MdDirSpec {
                dir: &home.join(rel),
                rel_prefix: &rel_prefix,
                source,
                canon_ws: None,
                ancestor_dir: None,
                confined_root: None,
                is_global: true,
            },
            seen_hashes,
            out,
        );
    }
}

/// Discover both trusted workspace rules (when `workspace_trusted` is `true`)
/// and global user rules, deduplicated by content SHA-256.
pub fn discover_all_instructions(
    workspace: Option<&Path>,
    home: Option<&Path>,
    workspace_trusted: bool,
) -> Vec<ProjectInstruction> {
    let mut out = Vec::new();
    let mut seen_hashes = HashSet::new();

    if workspace_trusted {
        if let Some(ws) = workspace {
            discover_project_instructions_into(ws, &mut seen_hashes, &mut out);
        }
    }
    if let Some(home) = home {
        collect_global_instructions_into(home, &mut seen_hashes, &mut out);
    }
    out
}

/// Discover all active rules using the process `HOME` and
/// [`crate::trust::is_workspace_trusted`].
pub fn discover_all_instructions_for(workspace: Option<&Path>) -> Vec<ProjectInstruction> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let trusted = workspace.is_some_and(crate::trust::is_workspace_trusted);
    discover_all_instructions(workspace, home.as_deref(), trusted)
}

fn render_rules_slice(files: Vec<ProjectInstruction>, active_paths: &[&str]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut out = String::from("Project instructions (absorbed from workspace):\n");
    let mut used = 0usize;
    let mut included = 0usize;
    let mut pointers: Vec<String> = Vec::new();

    for file in files {
        if file.trigger == RuleTrigger::StreamRegex {
            continue;
        }
        if !file.should_inline(active_paths) {
            pointers.push(file.pointer_line());
            continue;
        }
        let remaining = MAX_TOTAL_INSTRUCTIONS_BYTES.saturating_sub(used);
        // Once remaining inline budget is too tight for meaningful text,
        // gracefully demote remaining rules to 1-line pointers instead of
        // silently dropping them.
        if remaining < 512 && included > 0 {
            pointers.push(file.pointer_line());
            continue;
        }
        if remaining < 128 {
            pointers.push(file.pointer_line());
            continue;
        }
        let (snippet, budget_cut) = clamp_utf8(&file.body, remaining);
        let short_hash = &file.sha256[..12.min(file.sha256.len())];
        out.push_str(&format!(
            "--- {} ({}, sha256:{}) ---\n{}\n",
            file.relative_path, file.source, short_hash, snippet
        ));
        if file.truncated || budget_cut {
            out.push_str("[truncated for prompt budget]\n");
        }
        used = used.saturating_add(snippet.len());
        included += 1;
    }

    let mut pointer_bytes = 0usize;
    for pointer in pointers {
        if pointer_bytes + pointer.len() + 1 > MAX_POINTER_SECTION_BYTES {
            break;
        }
        out.push_str(&pointer);
        out.push('\n');
        pointer_bytes += pointer.len() + 1;
        included += 1;
    }

    if included == 0 {
        None
    } else {
        Some(out.trim_end().to_string())
    }
}

/// Render absorbed workspace project instructions as a bounded system-prompt
/// block when `trusted` is true. Untrusted workspaces return `None` to prevent
/// prompt injection from newly cloned repositories.
pub fn render_project_instructions_block(workspace: &Path, trusted: bool) -> Option<String> {
    if !trusted {
        return None;
    }
    let files = discover_project_instructions(workspace);
    render_rules_slice(files, &[])
}

/// Render both trusted workspace rules (only when `trusted == true`) AND
/// global user rules, evaluating `always_on` / `model_decision` / `glob`
/// triggers against `active_paths` and demoting over-budget or non-matching
/// rules to 1-line `[rule pointer]` entries.
pub fn render_all_instructions_block(
    workspace: Option<&Path>,
    home: Option<&Path>,
    trusted: bool,
    active_paths: &[&str],
) -> Option<String> {
    let files = discover_all_instructions(workspace, home, trusted);
    render_rules_slice(files, active_paths)
}

/// Render all active rules for `workspace` using process `HOME` and
/// [`crate::trust::is_workspace_trusted`].
pub fn render_instructions_for(workspace: Option<&Path>, active_paths: &[&str]) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let trusted = workspace.is_some_and(crate::trust::is_workspace_trusted);
    render_all_instructions_block(workspace, home.as_deref(), trusted, active_paths)
}

/// One compiled Time-Traveling Stream Rule (TTSR).
#[derive(Debug, Clone)]
pub struct CompiledTtsrRule {
    pub relative_path: String,
    pub sha256: String,
    pub pattern: String,
    pub body: String,
    pub regex: crate::hooks::Regex,
}

/// Compile all valid `RuleTrigger::StreamRegex` rules from `rules`, skipping
/// invalid regex patterns cleanly without panicking.
pub fn compile_ttsr_rules(rules: &[ProjectInstruction]) -> Vec<CompiledTtsrRule> {
    let mut out = Vec::new();
    for rule in rules {
        if rule.trigger != RuleTrigger::StreamRegex {
            continue;
        }
        for pattern in &rule.stream_patterns {
            let pat = pattern.trim();
            if pat.is_empty() {
                continue;
            }
            if let Ok(regex) = crate::hooks::Regex::new(pat) {
                out.push(CompiledTtsrRule {
                    relative_path: rule.relative_path.clone(),
                    sha256: rule.sha256.clone(),
                    pattern: pat.to_string(),
                    body: rule.body.clone(),
                    regex,
                });
            }
        }
    }
    out
}

/// Lightweight glob matcher supporting `*` (single segment), `**` (zero or
/// more segments), and `?` (single non-separator character) on POSIX paths.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("./");
    let target = path.trim().trim_start_matches("./");
    if pat.is_empty() {
        return false;
    }
    let pat_chars: Vec<char> = pat.chars().collect();
    let text_chars: Vec<char> = target.chars().collect();
    glob_match_slice(&pat_chars, &text_chars)
}

fn glob_match_slice(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    while pi < pat.len() {
        if pat[pi] == '*' {
            // Check for `**` (matches across `/`).
            if pi + 1 < pat.len() && pat[pi + 1] == '*' {
                let mut next_pi = pi + 2;
                // Consume optional following `/` so `**/foo.rs` also matches `foo.rs`.
                if next_pi < pat.len() && pat[next_pi] == '/' {
                    next_pi += 1;
                    // Try matching with zero segments (skipping `**/`) or advancing in text.
                    if glob_match_slice(&pat[next_pi..], &text[ti..]) {
                        return true;
                    }
                    let mut scan = ti;
                    while scan < text.len() {
                        if text[scan] == '/' && glob_match_slice(&pat[next_pi..], &text[scan + 1..])
                        {
                            return true;
                        }
                        scan += 1;
                    }
                    return false;
                }
                for next_ti in ti..=text.len() {
                    if glob_match_slice(&pat[next_pi..], &text[next_ti..]) {
                        return true;
                    }
                }
                return false;
            }
            // Single `*` matches anything except `/`.
            let next_pi = pi + 1;
            let mut next_ti = ti;
            loop {
                if glob_match_slice(&pat[next_pi..], &text[next_ti..]) {
                    return true;
                }
                if next_ti >= text.len() || text[next_ti] == '/' {
                    break;
                }
                next_ti += 1;
            }
            return false;
        }
        if ti >= text.len() {
            return false;
        }
        if pat[pi] == '?' {
            if text[ti] == '/' {
                return false;
            }
            pi += 1;
            ti += 1;
        } else if pat[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else {
            return false;
        }
    }
    ti == text.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    #[test]
    fn discovers_dedupes_and_gates_on_trust() {
        let dir = temp_dir("instructions");
        std::fs::write(dir.join("AGENTS.md"), "Use cargo test before committing.\n").unwrap();
        // Exact duplicate content under CLAUDE.md should be deduplicated.
        std::fs::write(dir.join("CLAUDE.md"), "Use cargo test before committing.\n").unwrap();
        std::fs::write(dir.join("GEMINI.md"), "Prefer concise Rust functions.\n").unwrap();

        let found = discover_project_instructions(&dir);
        let names: Vec<&str> = found.iter().map(|f| f.relative_path.as_str()).collect();
        assert_eq!(names, vec!["AGENTS.md", "GEMINI.md"]);

        assert!(render_project_instructions_block(&dir, false).is_none());
        let block = render_project_instructions_block(&dir, true).unwrap();
        assert!(block.contains("AGENTS.md"));
        assert!(block.contains("GEMINI.md"));
        assert!(!block.contains("CLAUDE.md"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escaping_workspace() {
        let dir = temp_dir("instructions-symlink");
        let outside = temp_dir("instructions-outside");
        let secret = outside.join("secret.md");
        std::fs::write(&secret, "do not read outside workspace").unwrap();
        std::os::unix::fs::symlink(&secret, dir.join("CLAUDE.md")).unwrap();

        let found = discover_project_instructions(&dir);
        assert!(found.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn walks_ancestors_to_repo_root_and_loads_rules_dirs_and_global_rules() {
        let root = temp_dir("instructions-hierarchy");
        let home = root.join("home");
        let repo = root.join("repo");
        let sub = repo.join("crates/core");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".agents/rules")).unwrap();
        std::fs::create_dir_all(sub.join(".morpheus/rules")).unwrap();
        std::fs::create_dir_all(home.join(".config/morpheus/rules")).unwrap();
        std::fs::create_dir_all(home.join(".gemini/config/rules")).unwrap();
        std::fs::create_dir_all(home.join(".claude")).unwrap();

        std::fs::write(repo.join("AGENTS.md"), "Repo-wide rule.\n").unwrap();
        std::fs::write(
            repo.join(".agents/rules/security.md"),
            "---\ndescription: Security checklist\ntrigger: always_on\n---\nNever leak secrets.\n",
        )
        .unwrap();
        std::fs::write(
            sub.join(".morpheus/rules/local.md"),
            "Subdirectory crate rule.\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".config/morpheus/AGENTS.md"),
            "Global Morpheus preference.\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/config/rules/style.md"),
            "---\ndescription: Global style guide\ntrigger: model_decision\n---\nPrefer clarity.\n",
        )
        .unwrap();

        // Untrusted workspace skips repo rules but still includes global user rules.
        let untrusted = render_all_instructions_block(Some(&sub), Some(&home), false, &[]).unwrap();
        assert!(untrusted.contains("Global Morpheus preference."));
        assert!(untrusted.contains("[rule pointer]"));
        assert!(untrusted.contains("Global style guide"));
        assert!(!untrusted.contains("Repo-wide rule."));
        assert!(!untrusted.contains("Subdirectory crate rule."));

        // Trusted workspace includes ancestor repo rules + subdir rules + global rules.
        let trusted = render_all_instructions_block(Some(&sub), Some(&home), true, &[]).unwrap();
        assert!(trusted.contains("Subdirectory crate rule."));
        assert!(trusted.contains("Repo-wide rule."));
        assert!(trusted.contains("Never leak secrets."));
        assert!(trusted.contains("Global Morpheus preference."));
        assert!(trusted.contains("[rule pointer]"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn frontmatter_triggers_and_over_budget_demote_to_rule_pointers() {
        let dir = temp_dir("instructions-triggers-budget");
        std::fs::create_dir_all(dir.join(".agents/rules")).unwrap();

        // Glob-triggered rule matching `**/*.rs`
        std::fs::write(
            dir.join(".agents/rules/rust.md"),
            "---\ndescription: Rust conventions\nglobs: [\"**/*.rs\"]\n---\nUse Result over unwrap.\n",
        )
        .unwrap();
        // Model-decision rule
        std::fs::write(
            dir.join(".agents/rules/release.md"),
            "---\ndescription: Release checklist\ntrigger: model_decision\n---\nTag and publish.\n",
        )
        .unwrap();

        // Without matching active paths, both rust.md and release.md become pointers.
        let no_match =
            render_all_instructions_block(Some(&dir), None, true, &["docs/README.md"]).unwrap();
        assert!(no_match.contains("[rule pointer] .agents/rules/rust.md — Rust conventions"));
        assert!(no_match.contains("[rule pointer] .agents/rules/release.md — Release checklist"));
        assert!(!no_match.contains("Use Result over unwrap."));

        // With matching Rust path, rust.md is inlined while release.md remains a pointer.
        let matched =
            render_all_instructions_block(Some(&dir), None, true, &["morpheus-runtime/src/lib.rs"])
                .unwrap();
        assert!(matched.contains("Use Result over unwrap."));
        assert!(matched.contains("[rule pointer] .agents/rules/release.md — Release checklist"));

        // Over-budget always-on rules demote gracefully to pointers instead of disappearing.
        let big_body = "x".repeat(MAX_INSTRUCTION_FILE_BYTES);
        for i in 0..4 {
            std::fs::write(
                dir.join(format!(".agents/rules/big-{i}.md")),
                format!(
                    "---\ndescription: Big rule {i}\ntrigger: always_on\n---\n{big_body} {i}\n"
                ),
            )
            .unwrap();
        }
        let rendered = render_project_instructions_block(&dir, true).unwrap();
        assert!(
            rendered.contains("[rule pointer] .agents/rules/big-3.md — Big rule 3"),
            "over-budget rule must demote to a pointer instead of vanishing:\n{rendered}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_matcher_handles_stars_double_stars_and_question_marks() {
        assert!(glob_matches("**/*.rs", "lib.rs"));
        assert!(glob_matches("**/*.rs", "src/foo/bar.rs"));
        assert!(!glob_matches("**/*.rs", "src/foo/bar.ts"));
        assert!(glob_matches("src/*.rs", "src/main.rs"));
        assert!(!glob_matches("src/*.rs", "src/sub/main.rs"));
        assert!(glob_matches("a?c.md", "abc.md"));
        assert!(!glob_matches("a?c.md", "a/c.md"));
    }

    #[test]
    fn ttsr_frontmatter_zero_token_omission_and_compilation() {
        let root = temp_dir("instructions-ttsr");
        let home = root.join("home");
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".morpheus/rules")).unwrap();
        std::fs::create_dir_all(home.join(".omp/agent/rules")).unwrap();

        // Explicit trigger: ttsr + single pattern
        std::fs::write(
            repo.join(".morpheus/rules/no-unwrap.md"),
            "---\ntrigger: ttsr\npattern: \"\\.unwrap\\(\\)\"\n---\nUse `?` or `.expect(...)` instead of `.unwrap()`.\n",
        )
        .unwrap();
        // Implicit trigger (omitted) + YAML list patterns + one invalid regex
        std::fs::write(
            repo.join(".morpheus/rules/no-rm-rf.md"),
            "---\npatterns:\n  - \"rm -rf /\"\n  - \"[invalid-regex\"\n---\nNever run destructive rm -rf /.\n",
        )
        .unwrap();
        // Global omp AGENTS.md and global omp TTSR rule
        std::fs::write(
            home.join(".omp/agent/AGENTS.md"),
            "Global omp AGENTS instruction.\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".omp/agent/rules/omp-stream.md"),
            "---\ntrigger: stream_regex\npattern: \"FORBIDDEN_OMP_TOKEN\"\n---\nDo not emit forbidden omp token.\n",
        )
        .unwrap();

        let all = discover_all_instructions(Some(&repo), Some(&home), true);
        let unwrap_rule = all
            .iter()
            .find(|r| r.relative_path.ends_with("no-unwrap.md"))
            .unwrap();
        assert_eq!(unwrap_rule.trigger, RuleTrigger::StreamRegex);
        assert_eq!(unwrap_rule.stream_patterns, vec![r"\.unwrap\(\)"]);
        assert!(!unwrap_rule.should_inline(&["src/lib.rs"]));

        let rm_rule = all
            .iter()
            .find(|r| r.relative_path.ends_with("no-rm-rf.md"))
            .unwrap();
        assert_eq!(rm_rule.trigger, RuleTrigger::StreamRegex);
        assert_eq!(rm_rule.stream_patterns.len(), 2);

        // Zero prompt tokens on normal turns: TTSR rules are neither inlined nor emitted as [rule pointer].
        let rendered = render_all_instructions_block(Some(&repo), Some(&home), true, &[]).unwrap();
        assert!(rendered.contains("Global omp AGENTS instruction."));
        assert!(!rendered.contains("no-unwrap.md"));
        assert!(!rendered.contains("no-rm-rf.md"));
        assert!(!rendered.contains("omp-stream.md"));
        assert!(!rendered.contains("Use `?` or `.expect(...)`"));
        assert!(!rendered.contains("[rule pointer]"));

        // Invalid regex is skipped cleanly without panicking; valid ones compile.
        let compiled = compile_ttsr_rules(&all);
        let patterns: Vec<&str> = compiled.iter().map(|c| c.pattern.as_str()).collect();
        assert!(patterns.contains(&r"\.unwrap\(\)"));
        assert!(patterns.contains(&"rm -rf /"));
        assert!(patterns.contains(&"FORBIDDEN_OMP_TOKEN"));
        assert!(!patterns.contains(&"[invalid-regex"));

        // Untrusted repo excludes workspace TTSR rules, keeps global omp TTSR rule.
        let untrusted_all = discover_all_instructions(Some(&repo), Some(&home), false);
        let untrusted_compiled = compile_ttsr_rules(&untrusted_all);
        assert_eq!(untrusted_compiled.len(), 1);
        assert_eq!(untrusted_compiled[0].pattern, "FORBIDDEN_OMP_TOKEN");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deduplicates_files_differing_only_in_inline_horizontal_spacing() {
        let dir = temp_dir("instructions-ws-dedup");
        let agents_raw = "npx hyperframes check        # lint + runtime\n";
        let claude_raw = "npx hyperframes check  # lint + runtime\n";
        std::fs::write(dir.join("AGENTS.md"), agents_raw).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), claude_raw).unwrap();

        let found = discover_project_instructions(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].relative_path, "AGENTS.md");
        // Exact raw sha256 of trimmed AGENTS.md is preserved.
        assert_eq!(found[0].sha256, sha256_hex(agents_raw.trim().as_bytes()));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
