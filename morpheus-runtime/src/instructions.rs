//! Cross-harness project instruction discovery (`AGENTS.md`, `CLAUDE.md`,
//! `GEMINI.md`, `.cursorrules`, `.github/copilot-instructions.md`).
//!
//! Absorbs the repo-level rules developers already maintain for other coding
//! harnesses so the built-in `morpheus` loop inherits project conventions
//! automatically. Deduplicates identical files by SHA-256, refuses symlinks
//! escaping the workspace root, and injects into the system prompt only for
//! trusted workspaces (`morpheus trust`).

use crate::hash::sha256_hex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Per-file byte cap when absorbing a project instruction file.
pub const MAX_INSTRUCTION_FILE_BYTES: usize = 8 * 1024;
/// Total byte cap across all absorbed project instruction files.
pub const MAX_TOTAL_INSTRUCTIONS_BYTES: usize = 16 * 1024;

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

/// One discovered project instruction file inside a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInstruction {
    pub relative_path: String,
    pub source: &'static str,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: usize,
    pub truncated: bool,
    pub body: String,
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

/// Discover non-empty project instruction files inside `workspace`.
///
/// Symlinks pointing outside `workspace` are ignored, and files with identical
/// content (e.g., `CLAUDE.md` symlinked to `AGENTS.md`) are deduplicated.
pub fn discover_project_instructions(workspace: &Path) -> Vec<ProjectInstruction> {
    let Ok(canon_root) = std::fs::canonicalize(workspace) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_hashes = HashSet::new();

    for &(rel, source) in CANDIDATES {
        let candidate = workspace.join(rel);
        let Ok(canon_file) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&canon_file) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let hash = sha256_hex(trimmed.as_bytes());
        if !seen_hashes.insert(hash.clone()) {
            continue;
        }
        let (body, truncated) = clamp_utf8(trimmed, MAX_INSTRUCTION_FILE_BYTES);
        out.push(ProjectInstruction {
            relative_path: rel.to_string(),
            source,
            path: canon_file,
            sha256: hash,
            bytes: trimmed.len(),
            truncated,
            body,
        });
    }
    out
}

/// Render absorbed project instructions as a bounded system-prompt block when
/// `trusted` is true. Untrusted workspaces return `None` to prevent prompt
/// injection from newly cloned repositories.
pub fn render_project_instructions_block(workspace: &Path, trusted: bool) -> Option<String> {
    if !trusted {
        return None;
    }
    let files = discover_project_instructions(workspace);
    if files.is_empty() {
        return None;
    }
    let mut out = String::from("Project instructions (absorbed from workspace):\n");
    let mut used = 0usize;
    let mut included = 0usize;
    for file in files {
        let remaining = MAX_TOTAL_INSTRUCTIONS_BYTES.saturating_sub(used);
        if remaining < 128 {
            break;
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
    if included == 0 {
        None
    } else {
        Some(out.trim_end().to_string())
    }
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
}
