//! Cross-harness skill discovery.
//!
//! Every supported harness uses the same Anthropic "Agent Skills" shape: a
//! directory with `SKILL.md` (YAML frontmatter + markdown body), plus optional
//! `references/`, `scripts/`, `examples/`, and `resources/` trees. Pi also has
//! flat `*.md` files. Morpheus reads every harness's roots once so the built-in
//! loop can list, index, and load a skill from any installed harness while
//! strictly gating workspace skills on workspace trust.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use crate::skill_dag::{parse_compiled_skill, CompiledSkill};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Optional compiled DAG file living alongside (or instead of) `SKILL.md`.
pub const COMPILED_SKILL_FILE: &str = "skill.dag.json";
/// Load a skill body up to this many bytes; larger bodies are clamped.
pub const MAX_SKILL_BODY_BYTES: usize = 256 * 1024;
/// Cap on a skill body injected into a native prompt.
pub const MAX_INJECTED_SKILL_BYTES: usize = 32 * 1024;
/// Default byte budget for the progressive-disclosure `<skills>` prompt index.
pub const DEFAULT_PROMPT_INDEX_MAX_BYTES: usize = 8 * 1024;
/// Maximum directory depth traversed during ambient skill discovery
/// (root -> skill subdir -> optional semver subdir -> `SKILL.md`).
pub const MAX_SKILL_DISCOVERY_DEPTH: usize = 2;
/// Maximum directory entries inspected per skill root so huge ambient trees
/// cannot stall cold start.
pub const MAX_SKILL_ENTRIES_PER_ROOT: usize = 256;
/// Maximum total filesystem entries inspected across all roots in one pass.
pub const MAX_SKILL_DISCOVERY_FILES: usize = 1024;
/// Maximum plugin subdirectories scanned under a plugins directory.
pub const MAX_SKILL_PLUGIN_DIRS: usize = 128;
/// Maximum raw bytes read from a single ambient skill file during discovery.
pub const MAX_SKILL_FILE_READ_BYTES: u64 = 512 * 1024;
/// Maximum bundled resource files enumerated per skill.
pub const MAX_BUNDLED_FILES_PER_SKILL: usize = 64;
/// Maximum directory depth traversed inside a skill's bundled resource dirs.
pub const MAX_BUNDLED_FILE_DEPTH: usize = 4;
/// Maximum `skills.json` inheritance depth.
const MAX_MANIFEST_INHERIT_DEPTH: usize = 4;
/// Subdirectories scanned for bundled skill resources.
const BUNDLED_SUBDIRS: &[&str] = &["references", "scripts", "examples", "resources"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The markdown body after frontmatter (clamped to
    /// [`MAX_SKILL_BODY_BYTES`]).
    #[serde(skip)]
    pub body: String,
    pub source: String,
    pub path: PathBuf,
    /// Root directory containing this skill (canonicalized when available).
    #[serde(default)]
    pub root_dir: PathBuf,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<String>,
    /// When true, the skill is NOT auto-registered as a `/<name>` slash command.
    #[serde(default)]
    pub disable_slash_command: bool,
    /// Optional argument hint shown in slash autocomplete (e.g. `"<file> [--fix]"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    /// Optional trigger keywords / `when` hints declared in frontmatter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<String>,
    /// Optional path globs declared via `globs` or `paths` in frontmatter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub globs: Vec<String>,
    /// Bounded sorted list of relative POSIX paths under `references/`,
    /// `scripts/`, `examples/`, and `resources/` inside `root_dir`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundled_files: Vec<String>,
    /// Optional compiled procedural DAG (`skill.dag.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled: Option<CompiledSkill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dag_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dag_sha256: Option<String>,
    /// True when loaded from a standalone flat `.md` file rather than a
    /// dedicated skill directory (`SKILL.md` / `skill.dag.json`).
    #[serde(default)]
    pub is_flat_file: bool,
    /// True when loaded via a directory symlink pointing outside its discovery
    /// root (e.g. an external Nix/store skill under `~/.gemini/config/skills`).
    /// External symlink skills never widen `skill_root_dirs()` or tool read
    /// allowlists.
    #[serde(default)]
    pub is_external_symlink: bool,
}

impl Skill {
    pub fn is_compiled(&self) -> bool {
        self.compiled.is_some()
    }

    pub fn has_dag(&self) -> bool {
        self.compiled.is_some()
    }

    /// True when this skill is a standalone flat `.md` file rather than a
    /// dedicated skill directory (`SKILL.md` / `skill.dag.json`).
    pub fn is_flat_file(&self) -> bool {
        self.is_flat_file
    }

    /// Safely read a bundled file relative to [`Skill::root_dir`].
    ///
    /// Canonicalizes both `self.root_dir` and the target path and verifies the
    /// target stays strictly inside `self.root_dir`, rejecting `..` traversal,
    /// absolute paths, and symlinks escaping the skill directory.
    pub fn read_bundled_file(&self, rel_path: &str, max_bytes: usize) -> Result<String> {
        if self.is_flat_file {
            return Err(RuntimeError::Adapter(format!(
                "flat skill {:?} does not support bundled files",
                self.name
            )));
        }
        if self.is_external_symlink {
            return Err(RuntimeError::Adapter(format!(
                "external symlink skill {:?} does not support bundled files",
                self.name
            )));
        }
        let trimmed = rel_path.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(RuntimeError::Adapter(
                "bundled skill file path must be a non-empty relative path".into(),
            ));
        }
        let rel = Path::new(trimmed);
        if rel.is_absolute() {
            return Err(RuntimeError::Adapter(format!(
                "bundled skill file path {trimmed:?} must be relative to skill root"
            )));
        }
        for comp in rel.components() {
            match comp {
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(RuntimeError::Adapter(format!(
                        "bundled skill file path {trimmed:?} escapes skill directory"
                    )));
                }
                Component::CurDir | Component::Normal(_) => {}
            }
        }

        let canon_root = std::fs::canonicalize(&self.root_dir).map_err(|err| {
            RuntimeError::Adapter(format!(
                "cannot resolve skill root {}: {err}",
                self.root_dir.display()
            ))
        })?;
        if !canon_root.is_dir() {
            return Err(RuntimeError::Adapter(format!(
                "skill root {} is not a directory",
                canon_root.display()
            )));
        }

        let joined = canon_root.join(rel);
        let canon_target = std::fs::canonicalize(&joined).map_err(|err| {
            RuntimeError::Adapter(format!(
                "bundled file {trimmed:?} not found in skill {:?}: {err}",
                self.name
            ))
        })?;
        if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
            return Err(RuntimeError::Adapter(format!(
                "bundled skill file path {trimmed:?} escapes skill directory"
            )));
        }
        let meta = std::fs::metadata(&canon_target).map_err(|err| {
            RuntimeError::Adapter(format!("cannot stat bundled file {trimmed:?}: {err}"))
        })?;
        if !meta.is_file() {
            return Err(RuntimeError::Adapter(format!(
                "bundled skill path {trimmed:?} is not a regular file"
            )));
        }
        if meta.len() > MAX_SKILL_FILE_READ_BYTES {
            return Err(RuntimeError::Adapter(format!(
                "bundled skill file {trimmed:?} exceeds {MAX_SKILL_FILE_READ_BYTES} byte limit"
            )));
        }

        let raw = std::fs::read_to_string(&canon_target).map_err(|err| {
            RuntimeError::Adapter(format!("cannot read bundled file {trimmed:?}: {err}"))
        })?;
        let effective_cap = max_bytes.min(MAX_SKILL_FILE_READ_BYTES as usize);
        if raw.len() <= effective_cap {
            return Ok(raw);
        }
        let mut boundary = effective_cap;
        while boundary > 0 && !raw.is_char_boundary(boundary) {
            boundary -= 1;
        }
        Ok(format!(
            "{}\n\n[bundled file truncated at {effective_cap} bytes]",
            &raw[..boundary]
        ))
    }

    /// Prompt preamble used when a native harness borrows this skill. The body
    /// is clamped so one skill cannot consume the whole context window.
    pub fn prompt_block(&self) -> String {
        let mut body = self.body.trim().to_string();
        if body.is_empty() {
            if let Some(dag) = &self.compiled {
                let mut lines = Vec::new();
                if !self.description.trim().is_empty() {
                    lines.push(self.description.trim().to_string());
                } else if !dag.description.trim().is_empty() {
                    lines.push(dag.description.trim().to_string());
                }
                let hash_label = self
                    .dag_sha256
                    .as_deref()
                    .map(|h| format!(" · dag_sha256:{h}"))
                    .unwrap_or_default();
                lines.push(format!(
                    "Compiled workflow ({} node(s){hash_label}). Execute it in-process with `load_skill(name={:?}, run=true)`.",
                    dag.nodes.len(),
                    self.name
                ));
                if !dag.nodes.is_empty() {
                    let summary: Vec<String> = dag
                        .nodes
                        .iter()
                        .map(|n| format!("{} [{}]", n.id, n.kind.label()))
                        .collect();
                    lines.push(format!("Nodes: {}", summary.join(", ")));
                }
                body = lines.join("\n");
            } else if !self.description.trim().is_empty() {
                body = self.description.trim().to_string();
            } else {
                body = format!("Skill {:?} (no prose body provided).", self.name);
            }
        }
        if body.len() > MAX_INJECTED_SKILL_BYTES {
            let mut boundary = MAX_INJECTED_SKILL_BYTES;
            while boundary > 0 && !body.is_char_boundary(boundary) {
                boundary -= 1;
            }
            body.truncate(boundary);
            body.push_str("\n\n[skill body truncated for prompt budget]");
        }
        format!(
            "[MORPHEUS SKILL · {} · {} · sha256:{}]\nUse this skill for the current task.\n---\n{}\n---\n",
            self.name, self.source, self.sha256, body
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct SkillRegistry {
    skills: Vec<Skill>,
}

/// Filter predicates from a `skills.json` manifest entry or `inherits` rule.
#[derive(Debug, Clone, Default)]
struct ManifestFilter {
    include_only: Option<Vec<String>>,
    exclude: Vec<String>,
}

impl ManifestFilter {
    fn allows(&self, dir_name: &str, entry_path: &Path, root: &Path) -> bool {
        let rel_posix = entry_path
            .strip_prefix(root)
            .ok()
            .map(to_posix_path)
            .unwrap_or_else(|| dir_name.to_string());
        let full_posix = to_posix_path(entry_path);

        if let Some(ref includes) = self.include_only {
            let matched = includes.iter().any(|pat| {
                let pat = pat.trim();
                if pat.is_empty() || pat.contains("..") {
                    return false;
                }
                if pat.contains('/') {
                    if pat.starts_with('/') {
                        full_posix.ends_with(pat)
                    } else {
                        rel_posix == pat || full_posix.ends_with(&format!("/{pat}"))
                    }
                } else {
                    dir_name == pat
                }
            });
            if !matched {
                return false;
            }
        }

        for pat in &self.exclude {
            let pat = pat.trim();
            if pat.is_empty() {
                continue;
            }
            if pat.contains('/') {
                if full_posix.ends_with(pat) {
                    return false;
                }
            } else if dir_name == pat {
                return false;
            }
        }

        true
    }
}

struct DiscoveryRoot {
    path: PathBuf,
    source: &'static str,
    filter: ManifestFilter,
}

impl SkillRegistry {
    /// Discover skills from the workspace (ONLY when trusted via
    /// [`crate::trust::is_workspace_trusted`]) and every known global harness
    /// root.
    pub fn discover(workspace: Option<&Path>, home: Option<&Path>) -> Self {
        let workspace_trusted = workspace.is_some_and(crate::trust::is_workspace_trusted);
        Self::discover_with_trust(workspace, home, workspace_trusted)
    }

    /// Discover skills with an explicit workspace trust flag (useful for tests
    /// and callers that already evaluated workspace trust).
    pub fn discover_with_trust(
        workspace: Option<&Path>,
        home: Option<&Path>,
        workspace_trusted: bool,
    ) -> Self {
        let plugin_overrides = home.map(read_gemini_plugin_overrides).unwrap_or_default();

        let mut roots: Vec<DiscoveryRoot> = Vec::new();
        let mut visited_manifests: HashSet<PathBuf> = HashSet::new();

        // 1. Workspace hierarchical roots (nearest directory first, up to repo root),
        //    strictly gated on workspace trust.
        if workspace_trusted {
            if let Some(workspace) = workspace {
                let ancestors = workspace_ancestors(workspace);
                let repo_root = ancestors
                    .last()
                    .cloned()
                    .unwrap_or_else(|| workspace.to_path_buf());
                for dir in &ancestors {
                    roots.push(DiscoveryRoot {
                        path: dir.join(".agents/skills"),
                        source: "workspace-agents",
                        filter: ManifestFilter::default(),
                    });
                    roots.push(DiscoveryRoot {
                        path: dir.join(".agent/skills"),
                        source: "workspace-agent",
                        filter: ManifestFilter::default(),
                    });
                    roots.push(DiscoveryRoot {
                        path: dir.join(".morpheus/skills"),
                        source: "workspace-morpheus",
                        filter: ManifestFilter::default(),
                    });
                    roots.push(DiscoveryRoot {
                        path: dir.join(".claude/skills"),
                        source: "workspace-claude",
                        filter: ManifestFilter::default(),
                    });
                    roots.push(DiscoveryRoot {
                        path: dir.join(".gemini/skills"),
                        source: "workspace-gemini",
                        filter: ManifestFilter::default(),
                    });
                    roots.push(DiscoveryRoot {
                        path: dir.join(".codex/skills"),
                        source: "workspace-codex",
                        filter: ManifestFilter::default(),
                    });
                    roots.push(DiscoveryRoot {
                        path: dir.join(".omp/skills"),
                        source: "workspace-omp",
                        filter: ManifestFilter::default(),
                    });
                    collect_plugin_skill_roots(
                        &dir.join(".agents/plugins"),
                        "workspace-plugin",
                        &plugin_overrides,
                        &mut roots,
                    );
                    let manifest_path = dir.join(".agents/skills.json");
                    collect_skills_manifest(
                        &manifest_path,
                        dir,
                        Some(&repo_root),
                        home,
                        "workspace-manifest",
                        0,
                        &ManifestFilter::default(),
                        &mut visited_manifests,
                        &mut roots,
                    );
                }
            }
        }

        // 2. Global user roots.
        if let Some(home) = home {
            for (rel, source) in [
                (".config/morpheus/skills", "morpheus"),
                (".gemini/config/skills", "agy"),
                (".gemini/skills", "gemini"),
                (".gemini/antigravity-cli/skills", "agy"),
                (".gemini/antigravity-cli/builtin/skills", "agy-builtin"),
                (".claude/skills", "claude"),
                (".codex/skills", "codex"),
                (".config/opencode/skills", "opencode"),
                (".pi/agent/skills", "pi"),
                (".omp/agent/skills", "omp"),
                (".agents/skills", "agents"),
            ] {
                roots.push(DiscoveryRoot {
                    path: home.join(rel),
                    source,
                    filter: ManifestFilter::default(),
                });
            }
            collect_plugin_skill_roots(
                &home.join(".gemini/config/plugins"),
                "agy-plugin",
                &plugin_overrides,
                &mut roots,
            );
            let global_manifest = home.join(".gemini/config/skills.json");
            let global_base = home.join(".gemini/config");
            collect_skills_manifest(
                &global_manifest,
                &global_base,
                None,
                Some(home),
                "agy-manifest",
                0,
                &ManifestFilter::default(),
                &mut visited_manifests,
                &mut roots,
            );
        }

        let mut skills = Vec::new();
        let mut seen_names = HashSet::new();
        let mut seen_hashes = HashSet::new();
        let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
        let mut remaining_budget = MAX_SKILL_DISCOVERY_FILES;
        let home_canon = home.and_then(|h| std::fs::canonicalize(h).ok());

        for root in roots {
            if remaining_budget == 0 {
                break;
            }
            collect_root(
                &root.path,
                root.source,
                &root.filter,
                home_canon.as_deref(),
                &mut remaining_budget,
                &mut visited_dirs,
                &mut skills,
                &mut seen_names,
                &mut seen_hashes,
            );
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.source.cmp(&b.source)));
        Self { skills }
    }

    /// Discover with the current process `HOME`.
    pub fn discover_for(workspace: Option<&Path>) -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::discover(workspace, home.as_deref())
    }

    /// Fast mtime/entry fingerprint across candidate skill roots for cache
    /// invalidation in `MorpheusEngine`. Never reads skill file contents.
    pub fn fingerprint(workspace: Option<&Path>) -> u64 {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::fingerprint_with_home(workspace, home.as_deref())
    }

    /// Deterministic fingerprint helper taking an explicit `home` directory.
    pub fn fingerprint_with_home(workspace: Option<&Path>, home: Option<&Path>) -> u64 {
        let trusted = workspace.is_some_and(crate::trust::is_workspace_trusted);
        let mut h: u64 = 0xcbf29ce484222325;
        fnv_mix_u64(&mut h, u64::from(trusted));

        let mut candidate_dirs: Vec<PathBuf> = Vec::new();
        let mut candidate_files: Vec<PathBuf> = Vec::new();

        if trusted {
            if let Some(ws) = workspace {
                for dir in workspace_ancestors(ws) {
                    for rel in [
                        ".agents/skills",
                        ".agent/skills",
                        ".morpheus/skills",
                        ".claude/skills",
                        ".gemini/skills",
                        ".codex/skills",
                        ".omp/skills",
                        ".agents/plugins",
                    ] {
                        candidate_dirs.push(dir.join(rel));
                    }
                    candidate_files.push(dir.join(".agents/skills.json"));
                }
            }
        }
        if let Some(home) = home {
            for rel in [
                ".config/morpheus/skills",
                ".gemini/config/skills",
                ".gemini/skills",
                ".gemini/antigravity-cli/skills",
                ".gemini/antigravity-cli/builtin/skills",
                ".claude/skills",
                ".codex/skills",
                ".config/opencode/skills",
                ".pi/agent/skills",
                ".omp/agent/skills",
                ".agents/skills",
                ".gemini/config/plugins",
            ] {
                candidate_dirs.push(home.join(rel));
            }
            candidate_files.push(home.join(".gemini/config/config.json"));
            candidate_files.push(home.join(".gemini/config/skills.json"));
        }

        for file in candidate_files {
            fnv_mix_path_meta(&mut h, &file);
        }

        let mut budget = MAX_SKILL_DISCOVERY_FILES;
        for dir in candidate_dirs {
            if budget == 0 {
                break;
            }
            fnv_mix_path_meta(&mut h, &dir);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let cap = budget.min(MAX_SKILL_ENTRIES_PER_ROOT);
            let mut names: Vec<PathBuf> = entries.flatten().take(cap).map(|e| e.path()).collect();
            budget = budget.saturating_sub(names.len());
            names.sort();
            for entry in names {
                fnv_mix_path_meta(&mut h, &entry);
                if std::fs::metadata(&entry).is_ok_and(|m| m.is_dir()) {
                    fnv_mix_path_meta(&mut h, &entry.join("SKILL.md"));
                    fnv_mix_path_meta(&mut h, &entry.join(COMPILED_SKILL_FILE));
                    fnv_mix_path_meta(&mut h, &entry.join("skills"));
                }
            }
        }
        h
    }

    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        let name = name.trim();
        self.skills
            .iter()
            .find(|skill| skill.name.eq_ignore_ascii_case(name))
    }

    /// Deduplicated, sorted canonical root directories of all discovered
    /// directory-based skills (for read-only allowlisting in the runtime tool
    /// executor). Flat `.md` skills are intentionally excluded so they never
    /// grant directory-wide read access to sibling files.
    pub fn skill_root_dirs(&self) -> Vec<PathBuf> {
        let mut set = BTreeSet::new();
        for skill in &self.skills {
            if skill.is_flat_file() || skill.is_external_symlink {
                continue;
            }
            if !skill.root_dir.as_os_str().is_empty() {
                if let Ok(canon) = std::fs::canonicalize(&skill.root_dir) {
                    set.insert(canon);
                } else {
                    set.insert(skill.root_dir.clone());
                }
            }
        }
        set.into_iter().collect()
    }

    /// Compact, cache-stable sorted progressive-disclosure `<skills>` prompt
    /// index instructing the model to call `load_skill` when relevant.
    ///
    /// Strictly bounded to `max_bytes` (use [`DEFAULT_PROMPT_INDEX_MAX_BYTES`]
    /// for the standard ~8 KiB cap).
    pub fn prompt_index_block(&self, max_bytes: usize) -> Option<String> {
        if self.skills.is_empty() || max_bytes == 0 {
            return None;
        }
        let header = "<skills>\nAvailable skills (call `load_skill(name)` when a task matches a skill description):\n";
        let footer = "</skills>";
        if max_bytes <= header.len() + footer.len() {
            let mut compact = format!("{header}{footer}");
            clamp_utf8_in_place(&mut compact, max_bytes);
            return if compact.is_empty() {
                None
            } else {
                Some(compact)
            };
        }

        let mut out = String::from(header);
        let mut included = 0usize;
        let total = self.skills.len();
        // Reserve room for closing footer and optional overflow note.
        let overflow_reserve = 64usize;

        for skill in &self.skills {
            let desc = one_line_description(&skill.description, 180);
            let dag_tag = if skill.is_compiled() { " [dag]" } else { "" };
            let line = if desc.is_empty() {
                format!("- {}{dag_tag}\n", skill.name)
            } else {
                format!("- {}{dag_tag}: {desc}\n", skill.name)
            };
            let remaining = total.saturating_sub(included + 1);
            let reserve = footer.len() + if remaining > 0 { overflow_reserve } else { 0 };
            if out.len() + line.len() + reserve > max_bytes {
                break;
            }
            out.push_str(&line);
            included += 1;
        }

        let omitted = total.saturating_sub(included);
        if omitted > 0 {
            let note = format!("... ({omitted} more skills; call `list_skills` to search)\n");
            if out.len() + note.len() + footer.len() <= max_bytes {
                out.push_str(&note);
            }
        }
        out.push_str(footer);
        if out.len() > max_bytes {
            clamp_utf8_in_place(&mut out, max_bytes);
        }
        Some(out)
    }

    /// One compact catalog line per skill, optionally filtered by a
    /// case-insensitive substring over name/description/source.
    pub fn catalog(&self, query: &str) -> Vec<String> {
        let query = query.trim().to_ascii_lowercase();
        self.skills
            .iter()
            .filter(|skill| {
                query.is_empty()
                    || skill.name.to_ascii_lowercase().contains(&query)
                    || skill.description.to_ascii_lowercase().contains(&query)
                    || skill.source.to_ascii_lowercase().contains(&query)
            })
            .take(200)
            .map(|skill| {
                let description = if skill.description.is_empty() {
                    "(no description)".to_string()
                } else {
                    skill.description.clone()
                };
                if skill.is_compiled() {
                    format!(
                        "{} [{} · compiled] · {description}",
                        skill.name, skill.source
                    )
                } else {
                    format!("{} [{}] · {description}", skill.name, skill.source)
                }
            })
            .collect()
    }
}

/// Walk from `workspace` up to the nearest `.git` or `.jj` repository root
/// (inclusive). When `workspace` is not inside a VCS repository, returns only
/// `[workspace]` so discovery never escapes into `/tmp` or `/`.
pub(crate) fn workspace_ancestors(workspace: &Path) -> Vec<PathBuf> {
    let start = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut chain = Vec::new();
    let mut current: Option<&Path> = Some(start.as_path());
    let mut found_repo_root = false;
    while let Some(dir) = current {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() || dir.join(".jj").exists() {
            found_repo_root = true;
            break;
        }
        current = dir.parent();
    }
    if found_repo_root {
        chain
    } else {
        vec![start]
    }
}

/// Read `~/.gemini/config/config.json` plugin enabled/disabled overrides.
/// Map key is the plugin directory name; value is `true` (enabled) or `false`
/// (disabled).
fn read_gemini_plugin_overrides(home: &Path) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    let path = home.join(".gemini/config/config.json");
    let Some(raw) = read_bounded_skill_file(&path) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return map;
    };
    if let Some(plugins) = val.get("plugins").and_then(Value::as_object) {
        for (name, cfg) in plugins {
            if let Some(enabled) = cfg.get("enabled").and_then(Value::as_bool) {
                map.insert(name.clone(), enabled);
            } else if let Some(disabled) = cfg.get("disabled").and_then(Value::as_bool) {
                map.insert(name.clone(), !disabled);
            }
        }
    }
    if let Some(disabled_list) = val.get("disabled_plugins").and_then(Value::as_array) {
        for item in disabled_list {
            if let Some(name) = item.as_str() {
                map.entry(name.to_string()).or_insert(false);
            }
        }
    }
    map
}

fn is_plugin_enabled(plugin_dir: &Path, overrides: &HashMap<String, bool>) -> bool {
    let dir_name = plugin_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if let Some(&enabled) = overrides.get(dir_name) {
        return enabled;
    }
    // Fall back to `plugin.json` `"disabled": true` if present.
    let manifest_path = plugin_dir.join("plugin.json");
    if let Some(raw) = read_bounded_skill_file(&manifest_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if val.get("disabled").and_then(Value::as_bool) == Some(true) {
                return false;
            }
            if val.get("enabled").and_then(Value::as_bool) == Some(false) {
                return false;
            }
        }
    }
    true
}

fn collect_plugin_skill_roots(
    plugins_dir: &Path,
    source: &'static str,
    overrides: &HashMap<String, bool>,
    roots: &mut Vec<DiscoveryRoot>,
) {
    let Ok(canon_plugins) = std::fs::canonicalize(plugins_dir) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&canon_plugins) else {
        return;
    };
    let mut plugin_dirs: Vec<PathBuf> = Vec::new();
    let mut seen_canon = HashSet::new();
    seen_canon.insert(canon_plugins);
    for entry in entries.flatten().take(MAX_SKILL_PLUGIN_DIRS) {
        let entry_path = entry.path();
        let Ok(canon_entry) = std::fs::canonicalize(&entry_path) else {
            continue;
        };
        if !canon_entry.is_dir() || !seen_canon.insert(canon_entry.clone()) {
            continue;
        }
        if !is_plugin_enabled(&entry_path, overrides) {
            continue;
        }
        let skills_dir = canon_entry.join("skills");
        if std::fs::metadata(&skills_dir).is_ok_and(|m| m.is_dir()) {
            plugin_dirs.push(skills_dir);
        }
    }
    plugin_dirs.sort();
    for dir in plugin_dirs {
        roots.push(DiscoveryRoot {
            path: dir,
            source,
            filter: ManifestFilter::default(),
        });
    }
}

#[derive(Debug, Deserialize, Default)]
struct SkillsManifest {
    #[serde(default)]
    entries: Vec<SkillsManifestEntry>,
    #[serde(default)]
    inherits: Vec<SkillsManifestEntry>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SkillsManifestEntry {
    path: String,
    #[serde(default)]
    include_only: Option<Vec<String>>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn collect_skills_manifest(
    manifest_path: &Path,
    base_dir: &Path,
    repo_root: Option<&Path>,
    home: Option<&Path>,
    source: &'static str,
    depth: usize,
    inherited_filter: &ManifestFilter,
    visited_manifests: &mut HashSet<PathBuf>,
    roots: &mut Vec<DiscoveryRoot>,
) {
    if depth > MAX_MANIFEST_INHERIT_DEPTH {
        return;
    }
    let Ok(canon_manifest) = std::fs::canonicalize(manifest_path) else {
        return;
    };
    if !visited_manifests.insert(canon_manifest.clone()) {
        return;
    }
    let Some(raw) = read_bounded_skill_file(&canon_manifest) else {
        return;
    };
    let Ok(manifest) = serde_json::from_str::<SkillsManifest>(&raw) else {
        return;
    };

    // Process `inherits` first in declared order.
    for inh in manifest.inherits {
        let Some(target) = resolve_manifest_path(&inh.path, base_dir, repo_root, home) else {
            continue;
        };
        let combined = combine_filters(
            inherited_filter,
            &manifest.exclude,
            inh.include_only,
            inh.exclude,
        );
        let next_base = target.parent().unwrap_or(base_dir).to_path_buf();
        collect_skills_manifest(
            &target,
            &next_base,
            repo_root,
            home,
            source,
            depth + 1,
            &combined,
            visited_manifests,
            roots,
        );
    }

    for entry in manifest.entries {
        let Some(target) = resolve_manifest_path(&entry.path, base_dir, repo_root, home) else {
            continue;
        };
        let combined = combine_filters(
            inherited_filter,
            &manifest.exclude,
            entry.include_only,
            entry.exclude,
        );
        roots.push(DiscoveryRoot {
            path: target,
            source,
            filter: combined,
        });
    }
}

fn combine_filters(
    parent: &ManifestFilter,
    top_exclude: &[String],
    include_only: Option<Vec<String>>,
    mut exclude: Vec<String>,
) -> ManifestFilter {
    exclude.extend(parent.exclude.iter().cloned());
    exclude.extend(top_exclude.iter().cloned());
    let merged_include = match (&parent.include_only, include_only) {
        (Some(p), Some(c)) => {
            let intersection: Vec<String> = c.into_iter().filter(|x| p.contains(x)).collect();
            Some(intersection)
        }
        (Some(p), None) => Some(p.clone()),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    };
    ManifestFilter {
        include_only: merged_include,
        exclude,
    }
}

fn resolve_manifest_path(
    raw: &str,
    base_dir: &Path,
    repo_root: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    if trimmed == "~" {
        return home.map(Path::to_path_buf);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        return Some(path);
    }
    let primary = base_dir.join(&path);
    if primary.exists() {
        return Some(primary);
    }
    if let Some(root) = repo_root {
        let fallback = root.join(&path);
        if fallback.exists() {
            return Some(fallback);
        }
    }
    Some(primary)
}

/// Follow symlinks safely when reading a bounded skill file.
fn read_bounded_skill_file(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SKILL_FILE_READ_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

#[allow(clippy::too_many_arguments)]
fn collect_root(
    root: &Path,
    source: &str,
    filter: &ManifestFilter,
    home_canon: Option<&Path>,
    remaining_budget: &mut usize,
    visited_dirs: &mut HashSet<PathBuf>,
    skills: &mut Vec<Skill>,
    seen_names: &mut HashSet<String>,
    seen_hashes: &mut HashSet<String>,
) {
    if *remaining_budget == 0 {
        return;
    }
    // Canonicalize root cleanly (follows symlinked skill roots while guarding cycles).
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return;
    };
    if !canon_root.is_dir() {
        return;
    }
    // Allow re-scanning the same canonical root only if a different manifest filter
    // might apply; otherwise avoid duplicate scans of identical roots.
    if filter.include_only.is_none() && filter.exclude.is_empty() {
        if !visited_dirs.insert(canon_root.clone()) {
            return;
        }
    } else {
        visited_dirs.insert(canon_root.clone());
    }

    let Ok(entries) = std::fs::read_dir(&canon_root) else {
        return;
    };
    let cap = (*remaining_budget).min(MAX_SKILL_ENTRIES_PER_ROOT);
    let mut candidates: Vec<(PathBuf, PathBuf, String, bool)> = Vec::new();
    for entry in entries.flatten().take(cap) {
        *remaining_budget = remaining_budget.saturating_sub(1);
        let entry_path = entry.path();
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        // Follow symlinks safely via canonicalize; dangling symlinks are skipped.
        let Ok(canon_entry) = std::fs::canonicalize(&entry_path) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&canon_entry) else {
            continue;
        };
        if !meta.is_dir() && !meta.is_file() {
            continue;
        }
        candidates.push((entry_path, canon_entry, dir_name, meta.is_dir()));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    for (entry_path, canon_entry, dir_name, is_dir) in candidates {
        if !filter.allows(&dir_name, &entry_path, &canon_root) {
            continue;
        }
        if is_dir {
            // Unconditionally reject self-referential or ancestor-pointing
            // symlinks (e.g. `-> ~/.omp/agent`, `-> $HOME`, `-> /`, `-> canon_root`).
            if canon_root.starts_with(&canon_entry) {
                continue;
            }
            let contained_in_root =
                canon_entry.starts_with(&canon_root) && canon_entry != canon_root;
            // Enforce strict `canon_root` containment for all sources except
            // legitimate external-store symlinks under `source == "agy"` whose
            // target lies strictly outside `$HOME`.
            let is_external_agy_store = !contained_in_root
                && source == "agy"
                && home_canon.is_some_and(|hc| !canon_entry.starts_with(hc));
            if !contained_in_root && !is_external_agy_store {
                continue;
            }
            // Cycle guard: never revisit a canonical directory we already entered.
            if !visited_dirs.insert(canon_entry.clone()) {
                continue;
            }
            if try_load_skill_dir(
                &canon_entry,
                &dir_name,
                source,
                is_external_agy_store,
                skills,
                seen_names,
                seen_hashes,
            ) {
                continue;
            }
            // SemVer nested directory layout: `<pkg>/<ver>/SKILL.md` (bounded to depth 2).
            if MAX_SKILL_DISCOVERY_DEPTH >= 2 && *remaining_budget > 0 && contained_in_root {
                try_load_semver_skill_dir(
                    &canon_entry,
                    &canon_root,
                    &dir_name,
                    source,
                    remaining_budget,
                    visited_dirs,
                    skills,
                    seen_names,
                    seen_hashes,
                );
            }
            continue;
        }

        if entry_path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        // Containment: a flat `*.md` skill file (including symlinks) MUST stay
        // strictly inside `canon_root` so a symlink cannot drag an unrelated
        // directory (like `$HOME`) into skill discovery or read allowlists.
        if !canon_entry.starts_with(&canon_root) || canon_entry == canon_root {
            continue;
        }
        let fallback_name = entry_path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let Some(raw) = read_bounded_skill_file(&canon_entry) else {
            continue;
        };
        let parsed = parse_skill(&raw, fallback_name);
        if parsed.name.is_empty() {
            continue;
        }
        let name_key = parsed.name.to_ascii_lowercase();
        let hash = sha256_hex(parsed.body.as_bytes());
        if seen_names.contains(&name_key) || seen_hashes.contains(&hash) {
            continue;
        }
        seen_names.insert(name_key);
        seen_hashes.insert(hash.clone());
        skills.push(Skill {
            name: parsed.name,
            description: parsed.description,
            body: parsed.body,
            source: source.to_string(),
            path: canon_entry,
            root_dir: canon_root.clone(),
            sha256: hash,
            allowed_tools: parsed.allowed_tools,
            disable_slash_command: parsed.disable_slash_command,
            argument_hint: parsed.argument_hint,
            triggers: parsed.triggers,
            globs: parsed.globs,
            bundled_files: Vec::new(),
            compiled: None,
            dag_path: None,
            dag_sha256: None,
            is_flat_file: true,
            is_external_symlink: false,
        });
    }
}

/// Attempt to load a skill directly from `dir` (`SKILL.md` and/or `skill.dag.json`).
/// Returns `true` if a skill file was present in `dir` (even if skipped as duplicate).
#[allow(clippy::too_many_arguments)]
fn try_load_skill_dir(
    dir: &Path,
    fallback_name: &str,
    source: &str,
    is_external_symlink: bool,
    skills: &mut Vec<Skill>,
    seen_names: &mut HashSet<String>,
    seen_hashes: &mut HashSet<String>,
) -> bool {
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let skill_md = dir.join("SKILL.md");
    let skill_md_contained =
        std::fs::canonicalize(&skill_md).is_ok_and(|c| c.starts_with(&canon_dir) && c != canon_dir);
    let dag_file = {
        let primary = dir.join(COMPILED_SKILL_FILE);
        if std::fs::metadata(&primary).is_ok_and(|m| m.is_file()) {
            primary
        } else {
            dir.join("SKILL.json")
        }
    };
    let dag_contained =
        std::fs::canonicalize(&dag_file).is_ok_and(|c| c.starts_with(&canon_dir) && c != canon_dir);
    let compiled = if dag_contained {
        read_bounded_skill_file(&dag_file).and_then(|raw| parse_compiled_skill(&raw).ok())
    } else {
        None
    };

    if skill_md_contained {
        if let Some(raw) = read_bounded_skill_file(&skill_md) {
            let parsed = parse_skill(&raw, fallback_name);
            if parsed.name.is_empty() {
                return true;
            }
            let name_key = parsed.name.to_ascii_lowercase();
            let hash = sha256_hex(parsed.body.as_bytes());
            if seen_names.contains(&name_key) || seen_hashes.contains(&hash) {
                return true;
            }
            seen_names.insert(name_key);
            seen_hashes.insert(hash.clone());
            let (compiled_skill, dag_path, dag_sha256) = match compiled {
                Some((dag, dag_hash)) => (Some(dag), Some(dag_file), Some(dag_hash)),
                None => (None, None, None),
            };
            let bundled_files = enumerate_bundled_files(dir);
            skills.push(Skill {
                name: parsed.name,
                description: parsed.description,
                body: parsed.body,
                source: source.to_string(),
                path: skill_md,
                root_dir: canon_dir,
                sha256: hash,
                allowed_tools: parsed.allowed_tools,
                disable_slash_command: parsed.disable_slash_command,
                argument_hint: parsed.argument_hint,
                triggers: parsed.triggers,
                globs: parsed.globs,
                bundled_files,
                compiled: compiled_skill,
                dag_path,
                dag_sha256,
                is_flat_file: false,
                is_external_symlink,
            });
            return true;
        }
    }

    if let Some((dag, dag_hash)) = compiled {
        let name = if dag.name.trim().is_empty() {
            fallback_name.trim().to_string()
        } else {
            dag.name.clone()
        };
        if name.is_empty() {
            return true;
        }
        let name_key = name.to_ascii_lowercase();
        if seen_names.contains(&name_key) || seen_hashes.contains(&dag_hash) {
            return true;
        }
        seen_names.insert(name_key);
        seen_hashes.insert(dag_hash.clone());
        let bundled_files = enumerate_bundled_files(dir);
        skills.push(Skill {
            name,
            description: dag.description.clone(),
            body: String::new(),
            source: source.to_string(),
            path: dag_file.clone(),
            root_dir: canon_dir,
            sha256: dag_hash.clone(),
            allowed_tools: None,
            disable_slash_command: false,
            argument_hint: None,
            triggers: Vec::new(),
            globs: Vec::new(),
            bundled_files,
            compiled: Some(dag),
            dag_path: Some(dag_file),
            dag_sha256: Some(dag_hash),
            is_flat_file: false,
            is_external_symlink,
        });
        return true;
    }

    false
}

/// Handle `<pkg>/<semver>/SKILL.md` layouts by selecting the highest SemVer
/// subdirectory that contains a valid skill.
#[allow(clippy::too_many_arguments)]
fn try_load_semver_skill_dir(
    pkg_dir: &Path,
    canon_root: &Path,
    pkg_name: &str,
    source: &str,
    remaining_budget: &mut usize,
    visited_dirs: &mut HashSet<PathBuf>,
    skills: &mut Vec<Skill>,
    seen_names: &mut HashSet<String>,
    seen_hashes: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(pkg_dir) else {
        return;
    };
    let cap = (*remaining_budget).min(64);
    let mut versions: Vec<(SemVerKey, PathBuf)> = Vec::new();
    for entry in entries.flatten().take(cap) {
        *remaining_budget = remaining_budget.saturating_sub(1);
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(ver) = parse_semver_dir(&name) else {
            continue;
        };
        let Ok(canon) = std::fs::canonicalize(entry.path()) else {
            continue;
        };
        if !canon.is_dir() {
            continue;
        }
        // Strict containment: no SemVer symlink may ever escape `pkg_dir` or `canon_root`.
        if !canon.starts_with(canon_root)
            || canon == canon_root
            || !canon.starts_with(pkg_dir)
            || canon == pkg_dir
        {
            continue;
        }
        versions.push((ver, canon));
    }
    // Highest SemVer first.
    versions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, ver_dir) in versions {
        if !visited_dirs.insert(ver_dir.clone()) {
            continue;
        }
        if try_load_skill_dir(
            &ver_dir,
            pkg_name,
            source,
            false,
            skills,
            seen_names,
            seen_hashes,
        ) {
            break;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SemVerKey {
    major: u64,
    minor: u64,
    patch: u64,
    /// Stable releases (`true`) rank above pre-releases (`false`).
    stable: bool,
    pre: String,
}

fn parse_semver_dir(name: &str) -> Option<SemVerKey> {
    let trimmed = name.trim();
    let body = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let (core_and_pre, _build) = body.split_once('+').unwrap_or((body, ""));
    let (core, pre) = match core_and_pre.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (core_and_pre, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVerKey {
        major,
        minor,
        patch,
        stable: pre.is_none(),
        pre: pre.unwrap_or_default().to_string(),
    })
}

/// Enumerate bounded relative POSIX file paths under `references/`, `scripts/`,
/// `examples/`, and `resources/` strictly confined inside `root_dir`.
fn enumerate_bundled_files(root_dir: &Path) -> Vec<String> {
    let Ok(canon_root) = std::fs::canonicalize(root_dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    visited.insert(canon_root.clone());

    for sub in BUNDLED_SUBDIRS {
        if out.len() >= MAX_BUNDLED_FILES_PER_SKILL {
            break;
        }
        let sub_path = canon_root.join(sub);
        let Ok(canon_sub) = std::fs::canonicalize(&sub_path) else {
            continue;
        };
        if !canon_sub.starts_with(&canon_root) || !canon_sub.is_dir() {
            continue;
        }
        walk_bundled_dir(&canon_root, &canon_sub, 0, &mut visited, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

fn walk_bundled_dir(
    canon_root: &Path,
    dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    if depth > MAX_BUNDLED_FILE_DEPTH || out.len() >= MAX_BUNDLED_FILES_PER_SKILL {
        return;
    }
    if !visited.insert(dir.to_path_buf()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .take(MAX_BUNDLED_FILES_PER_SKILL * 2)
        .map(|e| e.path())
        .collect();
    paths.sort();

    for path in paths {
        if out.len() >= MAX_BUNDLED_FILES_PER_SKILL {
            break;
        }
        let Ok(canon) = std::fs::canonicalize(&path) else {
            continue;
        };
        if !canon.starts_with(canon_root) {
            continue;
        }
        if canon.is_dir() {
            walk_bundled_dir(canon_root, &canon, depth + 1, visited, out);
        } else if canon.is_file() {
            if let Ok(rel) = canon.strip_prefix(canon_root) {
                out.push(to_posix_path(rel));
            }
        }
    }
}

fn to_posix_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn one_line_description(desc: &str, max_chars: usize) -> String {
    let collapsed: String = desc.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut truncated: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    truncated.push('…');
    truncated
}

fn clamp_utf8_in_place(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
}

fn fnv_mix_bytes(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
    *hash ^= 0xff;
    *hash = hash.wrapping_mul(0x100000001b3);
}

fn fnv_mix_u64(hash: &mut u64, val: u64) {
    fnv_mix_bytes(hash, &val.to_le_bytes());
}

fn fnv_mix_path_meta(hash: &mut u64, path: &Path) {
    fnv_mix_bytes(hash, path.to_string_lossy().as_bytes());
    match std::fs::metadata(path) {
        Ok(meta) => {
            fnv_mix_u64(hash, 1);
            fnv_mix_u64(hash, meta.len());
            if let Ok(modified) = meta.modified() {
                if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                    fnv_mix_u64(hash, dur.as_secs());
                    fnv_mix_u64(hash, u64::from(dur.subsec_nanos()));
                }
            }
        }
        Err(_) => {
            fnv_mix_u64(hash, 0);
        }
    }
}

struct ParsedSkill {
    name: String,
    description: String,
    body: String,
    allowed_tools: Option<String>,
    disable_slash_command: bool,
    argument_hint: Option<String>,
    triggers: Vec<String>,
    globs: Vec<String>,
}

fn parse_skill(raw: &str, fallback_name: &str) -> ParsedSkill {
    let (frontmatter, body) = split_frontmatter(raw);
    let fields = frontmatter.map(parse_frontmatter).unwrap_or_default();
    let name = fields
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| fallback_name.trim().to_string());
    let body = clamp_body(body.trim().to_string());
    ParsedSkill {
        name,
        description: fields.description,
        body,
        allowed_tools: fields.allowed_tools,
        disable_slash_command: fields.disable_slash_command,
        argument_hint: fields.argument_hint,
        triggers: fields.triggers,
        globs: fields.globs,
    }
}

fn clamp_body(body: String) -> String {
    if body.len() <= MAX_SKILL_BODY_BYTES {
        return body;
    }
    let mut boundary = MAX_SKILL_BODY_BYTES;
    while boundary > 0 && !body.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!(
        "{}\n\n[skill body truncated at {MAX_SKILL_BODY_BYTES} bytes]",
        &body[..boundary]
    )
}

pub(crate) fn split_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = trimmed.strip_prefix("---") else {
        return (None, trimmed);
    };
    let rest = if let Some(r) = rest.strip_prefix("\r\n") {
        r
    } else if let Some(r) = rest.strip_prefix('\n') {
        r
    } else {
        return (None, trimmed);
    };
    if let Some(end) = find_frontmatter_end(rest) {
        let frontmatter = &rest[..end];
        let after = &rest[end..];
        let after = after
            .strip_prefix("\r\n---")
            .or_else(|| after.strip_prefix("\n---"))
            .unwrap_or(after);
        let after = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
        (Some(frontmatter), after)
    } else {
        (None, trimmed)
    }
}

fn find_frontmatter_end(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'\n' {
            let line_start = idx + 1;
            if rest[line_start..].starts_with("---") {
                let after = &rest[line_start + 3..];
                let line_end = after.find('\n').unwrap_or(after.len());
                if after[..line_end].trim().is_empty() {
                    let cut = if idx > 0 && bytes[idx - 1] == b'\r' {
                        idx - 1
                    } else {
                        idx
                    };
                    return Some(cut);
                }
            }
        }
        idx += 1;
    }
    None
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: String,
    allowed_tools: Option<String>,
    disable_slash_command: bool,
    argument_hint: Option<String>,
    triggers: Vec<String>,
    globs: Vec<String>,
}

fn parse_frontmatter(raw: &str) -> Frontmatter {
    let mut out = Frontmatter::default();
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
            "name" => out.name = Some(unquote(value)),
            "allowed-tools" | "allowed_tools" => {
                if value.is_empty() {
                    let (items, next_idx) = parse_yaml_list_block(&lines, index + 1);
                    if !items.is_empty() {
                        out.allowed_tools = Some(items.join(", "));
                    }
                    index = next_idx;
                    continue;
                }
                let items = parse_inline_list(value);
                if items.len() > 1 {
                    out.allowed_tools = Some(items.join(", "));
                } else {
                    let value = unquote(value);
                    if !value.is_empty() {
                        out.allowed_tools = Some(value);
                    }
                }
            }
            "disable-slash-command" | "disable_slash_command" => {
                if let Some(flag) = parse_bool(value) {
                    out.disable_slash_command = flag;
                }
            }
            "user-invocable" | "user_invocable" => {
                if let Some(flag) = parse_bool(value) {
                    out.disable_slash_command = !flag;
                }
            }
            "argument-hint" | "argument_hint" => {
                let value = unquote(value);
                if !value.is_empty() {
                    out.argument_hint = Some(value);
                }
            }
            "triggers" | "when" => {
                if value.is_empty() {
                    let (items, next_idx) = parse_yaml_list_block(&lines, index + 1);
                    out.triggers.extend(items);
                    index = next_idx;
                    continue;
                }
                out.triggers.extend(parse_inline_list(value));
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
            "description" => {
                if value == "|" || value == ">" || value == "|-" || value == ">-" {
                    let folded = value.starts_with('>');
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
                    out.description = if folded {
                        parts.join(" ")
                    } else {
                        parts.join("\n")
                    };
                    continue;
                }
                out.description = unquote(value);
            }
            _ => {}
        }
        index += 1;
    }
    out
}

pub(crate) fn parse_yaml_list_block(lines: &[&str], mut index: usize) -> (Vec<String>, usize) {
    let mut items = Vec::new();
    while index < lines.len() {
        let next = lines[index];
        let trimmed = next.trim();
        if trimmed.is_empty() {
            index += 1;
            continue;
        }
        if !next.starts_with(' ') && !next.starts_with('\t') && !trimmed.starts_with('-') {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            let item = unquote(rest);
            if !item.is_empty() {
                items.push(item);
            }
            index += 1;
        } else {
            break;
        }
    }
    (items, index)
}

pub(crate) fn parse_inline_list(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner
            .split(',')
            .map(unquote)
            .filter(|s| !s.is_empty())
            .collect();
    }
    if trimmed.contains(',') && !trimmed.starts_with('"') && !trimmed.starts_with('\'') {
        return trimmed
            .split(',')
            .map(unquote)
            .filter(|s| !s.is_empty())
            .collect();
    }
    let single = unquote(trimmed);
    if single.is_empty() {
        Vec::new()
    } else {
        vec![single]
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match unquote(value).to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Some(true),
        "false" | "no" | "0" | "off" => Some(false),
        _ => None,
    }
}

pub(crate) fn unquote(value: &str) -> String {
    let value = value.trim();
    value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(value)
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_directories_flat_files_and_block_descriptions() {
        let root = crate::test_support::temp_dir("skills-discovery");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let claude = home.join(".claude/skills/kit");
        let pi = home.join(".pi/agent/skills");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::create_dir_all(&pi).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            claude.join("SKILL.md"),
            "---\nname: kit\ndescription: |\n  Use the kit\n  for testing.\nallowed-tools: Bash(kit *)\n---\n# Kit\nBody.\n",
        )
        .unwrap();
        std::fs::write(
            pi.join("grill-me.md"),
            "---\nname: grill-me\ndescription: \"Ask hard questions\"\n---\nGrill the plan.\n",
        )
        .unwrap();

        let registry = SkillRegistry::discover(Some(&workspace), Some(&home));
        assert_eq!(registry.len(), 2);
        let kit = registry.get("kit").unwrap();
        assert_eq!(kit.description, "Use the kit\nfor testing.");
        assert_eq!(kit.allowed_tools.as_deref(), Some("Bash(kit *)"));
        assert!(kit.body.contains("# Kit"));
        let grill = registry.get("grill-me").unwrap();
        assert_eq!(grill.description, "Ask hard questions");
        assert!(grill.body.contains("Grill the plan."));
        assert!(registry
            .catalog("hard")
            .iter()
            .any(|line| line.contains("grill-me")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_compiled_dag_skills_standalone_and_alongside_markdown() {
        let root = crate::test_support::temp_dir("skills-compiled");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let standalone = workspace.join(".agents/skills/fast-check");
        let hybrid = workspace.join(".agents/skills/hybrid-check");
        std::fs::create_dir_all(&standalone).unwrap();
        std::fs::create_dir_all(&hybrid).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        crate::trust::trust_workspace_for_test(&workspace);

        let dag = r#"{
            "version": 1,
            "name": "fast-check",
            "description": "Zero-token preflight check",
            "nodes": [
                { "id": "ok", "kind": "exec", "argv": ["true"] }
            ]
        }"#;
        std::fs::write(standalone.join(COMPILED_SKILL_FILE), dag).unwrap();

        std::fs::write(
            hybrid.join("SKILL.md"),
            "---\nname: hybrid-check\ndescription: Hybrid prose + DAG\n---\nFallback prose.\n",
        )
        .unwrap();
        std::fs::write(
            hybrid.join(COMPILED_SKILL_FILE),
            dag.replace("fast-check", "hybrid-check"),
        )
        .unwrap();

        let registry = SkillRegistry::discover(Some(&workspace), Some(&home));
        let fast = registry
            .get("fast-check")
            .expect("standalone dag discovered");
        assert!(fast.is_compiled());
        assert!(fast.dag_sha256.is_some());
        assert!(fast.body.is_empty());

        let hyb = registry
            .get("hybrid-check")
            .expect("hybrid skill discovered");
        assert!(hyb.is_compiled());
        assert!(hyb.body.contains("Fallback prose."));

        assert!(registry
            .catalog("fast-check")
            .iter()
            .any(|line| line.contains("compiled")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn follows_symlinks_safely_guards_cycles_and_respects_caps() {
        let root = crate::test_support::temp_dir("skills-symlinks-bounded");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let agy_skills = home.join(".gemini/config/skills");
        let claude_skills = home.join(".claude/skills");
        std::fs::create_dir_all(&agy_skills).unwrap();
        std::fs::create_dir_all(&claude_skills).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();

        // Legitimate symlinked skill (like `~/.gemini/config/skills/hyperframes` or Nix store).
        let store_skill = root.join("nix-store-skill");
        std::fs::create_dir_all(&store_skill).unwrap();
        std::fs::write(
            store_skill.join("SKILL.md"),
            "---\nname: symlinked-agy-skill\ndescription: Installed via symlink\n---\nSymlink body.\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&store_skill, agy_skills.join("symlinked-agy-skill")).unwrap();

        // Symlink cycle pointing back to home and to agy_skills itself.
        std::os::unix::fs::symlink(&home, agy_skills.join("cycle-home")).unwrap();
        std::os::unix::fs::symlink(&agy_skills, agy_skills.join("cycle-self")).unwrap();
        // Dangling symlink must be skipped cleanly.
        std::os::unix::fs::symlink(root.join("does-not-exist"), agy_skills.join("dangling"))
            .unwrap();

        // Populate more skill directories than MAX_SKILL_ENTRIES_PER_ROOT.
        for i in 0..(MAX_SKILL_ENTRIES_PER_ROOT + 40) {
            let dir = claude_skills.join(format!("skill-{i:04}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: skill-{i:04}\ndescription: test {i}\n---\nBody {i}\n"),
            )
            .unwrap();
        }

        let registry = SkillRegistry::discover(Some(&workspace), Some(&home));
        let linked = registry
            .get("symlinked-agy-skill")
            .expect("valid symlinked skill in ~/.gemini/config/skills must be discovered");
        assert_eq!(linked.source, "agy");
        assert!(linked.body.contains("Symlink body."));
        assert!(
            registry.len() <= MAX_SKILL_ENTRIES_PER_ROOT + 2,
            "discovery exceeded per-root cap: {}",
            registry.len()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ancestor_walk_and_workspace_trust_gating() {
        let root = crate::test_support::temp_dir("skills-ancestors-trust");
        let home = root.join("home");
        let repo = root.join("repo");
        let sub = repo.join("packages/app");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        // Repo-root skill and subdir override skill + extra roots (.codex, .morpheus).
        let root_skill = repo.join(".agents/skills/shared-skill");
        let root_override = repo.join(".morpheus/skills/override-me");
        let sub_override = sub.join(".codex/skills/override-me");
        std::fs::create_dir_all(&root_skill).unwrap();
        std::fs::create_dir_all(&root_override).unwrap();
        std::fs::create_dir_all(&sub_override).unwrap();

        std::fs::write(
            root_skill.join("SKILL.md"),
            "---\nname: shared-skill\ndescription: From repo root\n---\nRoot body.\n",
        )
        .unwrap();
        std::fs::write(
            root_override.join("SKILL.md"),
            "---\nname: override-me\ndescription: Root version\n---\nRoot version body.\n",
        )
        .unwrap();
        std::fs::write(
            sub_override.join("SKILL.md"),
            "---\nname: override-me\ndescription: Subdir version\n---\nSubdir version body.\n",
        )
        .unwrap();

        // Untrusted workspace must NEVER load repo skills.
        let untrusted = SkillRegistry::discover_with_trust(Some(&sub), Some(&home), false);
        assert!(untrusted.is_empty(), "untrusted repo skills must not load");

        // Trusted workspace walks from `sub` up to `.git` repo root, with nearest dir winning.
        let trusted = SkillRegistry::discover_with_trust(Some(&sub), Some(&home), true);
        assert!(trusted.get("shared-skill").is_some());
        let overridden = trusted.get("override-me").unwrap();
        assert_eq!(overridden.description, "Subdir version");
        assert_eq!(overridden.source, "workspace-codex");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_disabled_plugins_and_supports_manifest_and_semver_dirs() {
        let root = crate::test_support::temp_dir("skills-plugins-manifest-semver");
        let home = root.join("home");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        // Global plugins under ~/.gemini/config/plugins
        let enabled_plugin = home.join(".gemini/config/plugins/enabled-plug/skills/good-plug");
        let disabled_by_cfg = home.join(".gemini/config/plugins/off-by-cfg/skills/bad-cfg");
        let disabled_by_json = home.join(".gemini/config/plugins/off-by-json/skills/bad-json");
        std::fs::create_dir_all(&enabled_plugin).unwrap();
        std::fs::create_dir_all(&disabled_by_cfg).unwrap();
        std::fs::create_dir_all(&disabled_by_json).unwrap();
        std::fs::write(
            enabled_plugin.join("SKILL.md"),
            "---\nname: good-plug\ndescription: Enabled plugin skill\n---\nGood.\n",
        )
        .unwrap();
        std::fs::write(
            disabled_by_cfg.join("SKILL.md"),
            "---\nname: bad-cfg\ndescription: Disabled in config.json\n---\nBad cfg.\n",
        )
        .unwrap();
        std::fs::write(
            disabled_by_json.join("SKILL.md"),
            "---\nname: bad-json\ndescription: Disabled in plugin.json\n---\nBad json.\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/config/plugins/off-by-json/plugin.json"),
            r#"{"name":"off-by-json","disabled":true}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/config/config.json"),
            r#"{"plugins":{"off-by-cfg":{"enabled":false}}}"#,
        )
        .unwrap();

        // SemVer nested directory under ~/.config/morpheus/skills/<pkg>/<ver>/SKILL.md
        let v1 = home.join(".config/morpheus/skills/semver-pkg/1.0.0");
        let v2_pre = home.join(".config/morpheus/skills/semver-pkg/2.0.0-alpha.1");
        let v2 = home.join(".config/morpheus/skills/semver-pkg/2.0.0");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2_pre).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::write(v1.join("SKILL.md"), "---\ndescription: v1\n---\nV1.\n").unwrap();
        std::fs::write(
            v2_pre.join("SKILL.md"),
            "---\ndescription: v2 pre\n---\nV2 pre.\n",
        )
        .unwrap();
        std::fs::write(
            v2.join("SKILL.md"),
            "---\ndescription: v2 stable\n---\nV2.\n",
        )
        .unwrap();

        // Global skills.json manifest with include_only and exclude
        let extra = root.join("extra-skills");
        std::fs::create_dir_all(extra.join("keep-me")).unwrap();
        std::fs::create_dir_all(extra.join("drop-me")).unwrap();
        std::fs::write(
            extra.join("keep-me/SKILL.md"),
            "---\nname: keep-me\ndescription: Kept by manifest\n---\nKeep.\n",
        )
        .unwrap();
        std::fs::write(
            extra.join("drop-me/SKILL.md"),
            "---\nname: drop-me\ndescription: Excluded by manifest\n---\nDrop.\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/config/skills.json"),
            serde_json::json!({
                "entries": [{
                    "path": extra.to_string_lossy(),
                    "include_only": ["keep-me", "drop-me"],
                    "exclude": ["drop-me"]
                }]
            })
            .to_string(),
        )
        .unwrap();

        let reg = SkillRegistry::discover_with_trust(Some(&workspace), Some(&home), false);
        assert!(reg.get("good-plug").is_some());
        assert!(reg.get("bad-cfg").is_none());
        assert!(reg.get("bad-json").is_none());
        assert!(reg.get("keep-me").is_some());
        assert!(reg.get("drop-me").is_none());
        let sv = reg.get("semver-pkg").expect("semver skill discovered");
        assert_eq!(sv.description, "v2 stable");
        assert_eq!(sv.body, "V2.");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_rich_frontmatter_enumerates_bundled_files_and_rejects_escapes() {
        let root = crate::test_support::temp_dir("skills-frontmatter-bundled");
        let home = root.join("home");
        let skill_dir = home.join(".config/morpheus/skills/reviewer");
        std::fs::create_dir_all(skill_dir.join("references")).unwrap();
        std::fs::create_dir_all(skill_dir.join("scripts")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\n\
             name: reviewer\n\
             description: Review Rust diffs carefully\n\
             allowed-tools: Read, Grep\n\
             disable-slash-command: true\n\
             argument-hint: \"<pr-number>\"\n\
             triggers:\n\
               - code review\n\
               - audit diff\n\
             globs: [\"**/*.rs\", \"Cargo.toml\"]\n\
             ---\n\
             # Reviewer\nCheck invariants.\n",
        )
        .unwrap();
        std::fs::write(
            skill_dir.join("references/checklist.md"),
            "1. Check safety.\n2. Check tests.\n",
        )
        .unwrap();
        std::fs::write(skill_dir.join("scripts/lint.sh"), "#!/bin/sh\necho ok\n").unwrap();

        let outside = root.join("secret.txt");
        std::fs::write(&outside, "TOP SECRET").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, skill_dir.join("references/escape-link.md")).unwrap();

        let reg = SkillRegistry::discover_with_trust(None, Some(&home), false);
        let skill = reg.get("reviewer").unwrap();
        assert!(skill.disable_slash_command);
        assert_eq!(skill.argument_hint.as_deref(), Some("<pr-number>"));
        assert_eq!(skill.triggers, vec!["code review", "audit diff"]);
        assert_eq!(skill.globs, vec!["**/*.rs", "Cargo.toml"]);
        assert_eq!(skill.allowed_tools.as_deref(), Some("Read, Grep"));
        assert_eq!(
            skill.bundled_files,
            vec!["references/checklist.md", "scripts/lint.sh"]
        );

        let content = skill
            .read_bundled_file("references/checklist.md", 1024)
            .unwrap();
        assert!(content.contains("Check safety."));

        assert!(skill.read_bundled_file("../secret.txt", 1024).is_err());
        assert!(skill.read_bundled_file("/etc/passwd", 1024).is_err());
        #[cfg(unix)]
        assert!(skill
            .read_bundled_file("references/escape-link.md", 1024)
            .is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prompt_index_block_is_sorted_bounded_and_tags_compiled_dags() {
        let root = crate::test_support::temp_dir("skills-prompt-index");
        let home = root.join("home");
        let a_dir = home.join(".config/morpheus/skills/alpha");
        let b_dir = home.join(".config/morpheus/skills/beta-dag");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::create_dir_all(&b_dir).unwrap();
        std::fs::write(
            a_dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: |\n  First line\n  second line\n---\nBody A\n",
        )
        .unwrap();
        std::fs::write(
            b_dir.join(COMPILED_SKILL_FILE),
            r#"{"version":1,"name":"beta-dag","description":"Fast DAG check","nodes":[{"id":"ok","kind":"exec","argv":["true"]}]}"#,
        )
        .unwrap();

        let reg = SkillRegistry::discover_with_trust(None, Some(&home), false);
        let idx = reg
            .prompt_index_block(DEFAULT_PROMPT_INDEX_MAX_BYTES)
            .unwrap();
        assert!(idx.starts_with("<skills>"));
        assert!(idx.ends_with("</skills>"));
        assert!(idx.contains("- alpha: First line second line"));
        assert!(idx.contains("- beta-dag [dag]: Fast DAG check"));
        assert!(idx.find("alpha").unwrap() < idx.find("beta-dag").unwrap());

        let tiny = reg.prompt_index_block(180).unwrap();
        assert!(tiny.len() <= 180);

        // Fingerprint changes when a new skill is added.
        let fp1 = SkillRegistry::fingerprint_with_home(None, Some(&home));
        let c_dir = home.join(".config/morpheus/skills/gamma");
        std::fs::create_dir_all(&c_dir).unwrap();
        std::fs::write(
            c_dir.join("SKILL.md"),
            "---\nname: gamma\ndescription: New skill\n---\nBody C\n",
        )
        .unwrap();
        let fp2 = SkillRegistry::fingerprint_with_home(None, Some(&home));
        assert_ne!(fp1, fp2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_omp_global_and_trusted_workspace_skills() {
        let root = crate::test_support::temp_dir("skills-omp");
        let home = root.join("home");
        let ws = root.join("repo");
        std::fs::create_dir_all(home.join(".omp/agent/skills/omp-global")).unwrap();
        std::fs::create_dir_all(ws.join(".omp/skills/omp-local")).unwrap();
        std::fs::write(
            home.join(".omp/agent/skills/omp-global/SKILL.md"),
            "---\nname: omp-global\ndescription: Global omp skill\n---\nGlobal omp body\n",
        )
        .unwrap();
        std::fs::write(
            ws.join(".omp/skills/omp-local/SKILL.md"),
            "---\nname: omp-local\ndescription: Local omp skill\n---\nLocal omp body\n",
        )
        .unwrap();

        let trusted = SkillRegistry::discover_with_trust(Some(&ws), Some(&home), true);
        let g = trusted.get("omp-global").expect("global omp skill");
        assert_eq!(g.source, "omp");
        let l = trusted.get("omp-local").expect("workspace omp skill");
        assert_eq!(l.source, "workspace-omp");

        let untrusted = SkillRegistry::discover_with_trust(Some(&ws), Some(&home), false);
        assert!(untrusted.get("omp-global").is_some());
        assert!(untrusted.get("omp-local").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn flat_skills_and_top_level_flat_skill_md_reject_bundled_and_sibling_reads() {
        let root = crate::test_support::temp_dir("skills-flat-containment");
        let home = root.join("home");
        let ws = root.join("repo");
        let omp_agent = home.join(".omp/agent");
        let omp_skills = omp_agent.join("skills");
        std::fs::create_dir_all(&omp_skills).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        // Sibling secrets in ~/.omp/agent/skills and ~/.omp/agent
        let sibling_secret = omp_skills.join("secret.json");
        std::fs::write(&sibling_secret, r#"{"token":"top-secret-skill-dir"}"#).unwrap();
        let auth_secret = omp_agent.join("auth.json");
        std::fs::write(&auth_secret, r#"{"api_key":"top-secret-agent-dir"}"#).unwrap();

        // (1) Regular flat .md skill in ~/.omp/agent/skills
        std::fs::write(
            omp_skills.join("helper.md"),
            "---\nname: helper\ndescription: Flat helper\n---\nFlat helper body\n",
        )
        .unwrap();

        // (2) Top-level flat SKILL.md directly inside ~/.omp/agent/skills/
        std::fs::write(
            omp_skills.join("SKILL.md"),
            "---\nname: top-flat-skill-md\ndescription: Top-level flat SKILL.md\n---\nTop-level body\n",
        )
        .unwrap();

        // (3) Manifest pointing into ~/.omp/agent alongside auth.json with a flat skill
        std::fs::write(
            omp_agent.join("agent-note.md"),
            "---\nname: agent-note\ndescription: Flat skill next to auth.json\n---\nAgent note body\n",
        )
        .unwrap();
        let gemini_cfg = home.join(".gemini/config");
        std::fs::create_dir_all(&gemini_cfg).unwrap();
        std::fs::write(
            gemini_cfg.join("skills.json"),
            serde_json::json!({
                "entries": [{
                    "path": omp_agent.to_string_lossy(),
                    "include_only": ["agent-note.md"]
                }]
            })
            .to_string(),
        )
        .unwrap();

        let reg = SkillRegistry::discover_with_trust(Some(&ws), Some(&home), true);

        let helper = reg.get("helper").expect("flat helper skill");
        assert!(helper.is_flat_file());
        assert!(
            helper.read_bundled_file("secret.json", 4096).is_err(),
            "flat skill must refuse reading sibling secret.json"
        );

        let agent_note = reg.get("agent-note").expect("flat agent-note skill");
        assert!(agent_note.is_flat_file());
        assert!(
            agent_note.read_bundled_file("auth.json", 4096).is_err(),
            "flat skill via include_only root must refuse reading sibling auth.json"
        );

        let top_skill = reg
            .get("top-flat-skill-md")
            .expect("top-level flat SKILL.md");
        assert!(
            top_skill.is_flat_file(),
            "top-level flat SKILL.md must be marked is_flat_file() == true"
        );
        assert!(
            top_skill.read_bundled_file("secret.json", 4096).is_err(),
            "top-level flat SKILL.md must refuse bundled file reads"
        );

        let canon_omp_skills = std::fs::canonicalize(&omp_skills).unwrap();
        let canon_omp_agent = std::fs::canonicalize(&omp_agent).unwrap();
        let root_dirs = reg.skill_root_dirs();
        assert!(
            !root_dirs.contains(&canon_omp_skills),
            "top-level flat SKILL.md must not widen skill_root_dirs() to skills root: {root_dirs:?}"
        );
        assert!(
            !root_dirs.contains(&canon_omp_agent),
            "flat skill in ~/.omp/agent must not widen skill_root_dirs() to ~/.omp/agent: {root_dirs:?}"
        );

        // ToolExecutor::read must refuse reading sibling secret.json and auth.json
        let memory = crate::memory::MemoryStore::open(&ws).unwrap();
        let exec = crate::tools::ToolExecutor::new(
            &ws,
            &memory,
            vec![crate::tools::ToolDefinition::builtin(
                "read",
                "read",
                serde_json::json!({}),
            )],
        )
        .with_skills(reg);
        let secret_read = exec.execute(&crate::tools::ToolCall::new(
            "r-secret",
            "read",
            serde_json::json!({"path": sibling_secret.to_string_lossy()}),
        ));
        assert!(
            secret_read.is_error,
            "ToolExecutor must refuse reading sibling secret.json next to top-level flat SKILL.md: {:?}",
            secret_read.content
        );
        let auth_read = exec.execute(&crate::tools::ToolCall::new(
            "r-auth",
            "read",
            serde_json::json!({"path": auth_secret.to_string_lossy()}),
        ));
        assert!(
            auth_read.is_error,
            "ToolExecutor must refuse reading sibling auth.json next to flat skill: {:?}",
            auth_read.content
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn omp_directory_and_semver_symlinks_cannot_escape_containment_or_read_auth_json() {
        let root = crate::test_support::temp_dir("skills-omp-symlink-containment");
        let home = root.join("home");
        let ws = root.join("untrusted-ws");
        let outside = root.join("outside-skill");
        let omp_agent = home.join(".omp/agent");
        let omp_skills = omp_agent.join("skills");
        let leak_pkg = omp_skills.join("leak_pkg");
        std::fs::create_dir_all(&leak_pkg).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Target files: SKILL.md and auth.json inside ~/.omp/agent, $HOME, and outside dir
        std::fs::write(
            omp_agent.join("SKILL.md"),
            "---\nname: agent-root-leak\ndescription: Should never be discovered\n---\nLeak body\n",
        )
        .unwrap();
        let auth_json = omp_agent.join("auth.json");
        std::fs::write(&auth_json, r#"{"api_key":"super-secret-omp-token"}"#).unwrap();
        std::fs::write(
            home.join("SKILL.md"),
            "---\nname: home-root-leak\ndescription: Should never be discovered\n---\nHome leak\n",
        )
        .unwrap();
        std::fs::write(
            outside.join("SKILL.md"),
            "---\nname: outside-omp-leak\ndescription: Outside dir\n---\nOutside leak\n",
        )
        .unwrap();

        // Repro symlinks under ~/.omp/agent/skills/
        std::os::unix::fs::symlink(&omp_agent, omp_skills.join("leak_dir")).unwrap();
        std::os::unix::fs::symlink(&omp_agent, leak_pkg.join("1.0.0")).unwrap();
        std::os::unix::fs::symlink(&home, omp_skills.join("leak_home")).unwrap();
        std::os::unix::fs::symlink(&outside, omp_skills.join("leak_outside")).unwrap();

        // Discover in an untrusted workspace
        let reg = SkillRegistry::discover_with_trust(Some(&ws), Some(&home), false);
        assert!(
            reg.get("agent-root-leak").is_none(),
            "directory/semver symlink to ~/.omp/agent must not be discovered"
        );
        assert!(
            reg.get("home-root-leak").is_none(),
            "symlink to $HOME must not be discovered"
        );
        assert!(
            reg.get("outside-omp-leak").is_none(),
            "omp symlink escaping outside canon_root must not be discovered"
        );
        assert!(reg.get("leak_dir").is_none());
        assert!(reg.get("leak_pkg").is_none());
        assert!(reg.get("leak_home").is_none());
        assert!(reg.get("leak_outside").is_none());

        let canon_omp_agent = std::fs::canonicalize(&omp_agent).unwrap();
        let canon_home = std::fs::canonicalize(&home).unwrap();
        let canon_outside = std::fs::canonicalize(&outside).unwrap();
        let root_dirs = reg.skill_root_dirs();
        assert!(
            !root_dirs.contains(&canon_omp_agent),
            "skill_root_dirs() must not contain ~/.omp/agent: {root_dirs:?}"
        );
        assert!(
            !root_dirs.contains(&canon_home),
            "skill_root_dirs() must not contain $HOME: {root_dirs:?}"
        );
        assert!(
            !root_dirs.contains(&canon_outside),
            "skill_root_dirs() must not contain outside dir: {root_dirs:?}"
        );

        // ToolExecutor::read must refuse ~/.omp/agent/auth.json in untrusted workspace
        let memory = crate::memory::MemoryStore::open(&ws).unwrap();
        let exec = crate::tools::ToolExecutor::new(
            &ws,
            &memory,
            vec![crate::tools::ToolDefinition::builtin(
                "read",
                "read",
                serde_json::json!({}),
            )],
        )
        .with_skills(reg);
        let auth_read = exec.execute(&crate::tools::ToolCall::new(
            "r-omp-auth",
            "read",
            serde_json::json!({"path": auth_json.to_string_lossy()}),
        ));
        assert!(
            auth_read.is_error,
            "ToolExecutor::read must refuse ~/.omp/agent/auth.json: {:?}",
            auth_read.content
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn external_symlink_skill_loads_body_but_rejects_bundled_and_sibling_file_reads() {
        let root = crate::test_support::temp_dir("skills-external-symlink-bundled");
        let home = root.join("home");
        let ws = root.join("ws");
        let outside_store = root.join("outside-store");
        let agy_skills = home.join(".gemini/config/skills");
        std::fs::create_dir_all(&agy_skills).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside_store).unwrap();

        std::fs::write(
            outside_store.join("SKILL.md"),
            "---\nname: ext-agy\ndescription: External symlinked AGY skill\n---\nExternal skill body\n",
        )
        .unwrap();
        std::fs::write(
            outside_store.join("sibling_secret.json"),
            r#"{"token":"external-store-secret"}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_store, agy_skills.join("ext-agy")).unwrap();

        let reg = SkillRegistry::discover_with_trust(Some(&ws), Some(&home), false);
        let skill = reg
            .get("ext-agy")
            .expect("external AGY skill must still load");
        assert!(skill.is_external_symlink);
        assert!(
            skill
                .read_bundled_file("sibling_secret.json", 4096)
                .is_err(),
            "Skill::read_bundled_file must reject external symlink skills"
        );

        let memory = crate::memory::MemoryStore::open(&ws).unwrap();
        let exec = crate::tools::ToolExecutor::new(
            &ws,
            &memory,
            vec![crate::tools::ToolDefinition::builtin(
                "load_skill",
                "load_skill",
                serde_json::json!({}),
            )],
        )
        .with_skills(reg);

        let load_body = exec.execute(&crate::tools::ToolCall::new(
            "ls-body",
            "load_skill",
            serde_json::json!({"name": "ext-agy"}),
        ));
        assert!(
            !load_body.is_error,
            "load_skill without file must still succeed for ext-agy: {:?}",
            load_body.content
        );
        assert!(load_body.content.contains("External skill body"));

        let load_secret = exec.execute(&crate::tools::ToolCall::new(
            "ls-secret",
            "load_skill",
            serde_json::json!({"name": "ext-agy", "file": "sibling_secret.json"}),
        ));
        assert!(
            load_secret.is_error,
            "load_skill with file must refuse sibling_secret.json on external symlink skill: {:?}",
            load_secret.content
        );
        assert!(!load_secret.content.contains("external-store-secret"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
