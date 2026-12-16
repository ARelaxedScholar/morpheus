//! Cross-harness skill discovery.
//!
//! Every supported harness uses the same Anthropic "Agent Skills" shape: a
//! directory with `SKILL.md` (YAML frontmatter + markdown body), plus an
//! optional `references/` and `scripts/` tree. Pi also has flat `*.md` files.
//! Morpheus reads every harness's roots once so the built-in loop can list and
//! load a skill that belongs to another harness.

use crate::hash::sha256_hex;
use crate::skill_dag::{parse_compiled_skill, CompiledSkill};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Optional compiled DAG file living alongside (or instead of) `SKILL.md`.
pub const COMPILED_SKILL_FILE: &str = "skill.dag.json";
/// Load a skill body up to this many bytes; larger bodies are clamped.
pub const MAX_SKILL_BODY_BYTES: usize = 256 * 1024;
/// Cap on a skill body injected into a native prompt.
pub const MAX_INJECTED_SKILL_BYTES: usize = 32 * 1024;
/// Maximum directory depth traversed during ambient skill discovery
/// (root -> skill subdir -> `SKILL.md`).
pub const MAX_SKILL_DISCOVERY_DEPTH: usize = 2;
/// Maximum directory entries inspected per skill root so huge ambient trees
/// cannot stall cold start.
pub const MAX_SKILL_ENTRIES_PER_ROOT: usize = 256;
/// Maximum total filesystem entries inspected across all roots in one pass.
pub const MAX_SKILL_DISCOVERY_FILES: usize = 1024;
/// Maximum plugin subdirectories scanned under `~/.gemini/config/plugins`.
pub const MAX_SKILL_PLUGIN_DIRS: usize = 128;
/// Maximum raw bytes read from a single ambient skill file during discovery.
pub const MAX_SKILL_FILE_READ_BYTES: u64 = 512 * 1024;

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
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<String>,
    /// Optional compiled procedural DAG (`skill.dag.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled: Option<CompiledSkill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dag_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dag_sha256: Option<String>,
}

impl Skill {
    pub fn is_compiled(&self) -> bool {
        self.compiled.is_some()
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

impl SkillRegistry {
    /// Discover skills from the workspace and every known harness root.
    pub fn discover(workspace: Option<&Path>, home: Option<&Path>) -> Self {
        let mut roots: Vec<(PathBuf, &'static str)> = Vec::new();
        if let Some(workspace) = workspace {
            roots.push((workspace.join(".agents/skills"), "workspace-agents"));
            roots.push((workspace.join(".claude/skills"), "workspace-claude"));
        }
        if let Some(home) = home {
            roots.push((home.join(".agents/skills"), "agents"));
            roots.push((home.join(".claude/skills"), "claude"));
            roots.push((home.join(".pi/agent/skills"), "pi"));
            roots.push((home.join(".gemini/antigravity-cli/skills"), "agy"));
            roots.push((
                home.join(".gemini/antigravity-cli/builtin/skills"),
                "agy-builtin",
            ));
            let plugins = home.join(".gemini/config/plugins");
            if !plugins.is_symlink() {
                if let Ok(entries) = std::fs::read_dir(&plugins) {
                    let mut plugin_dirs: Vec<PathBuf> = Vec::new();
                    for entry in entries.flatten().take(MAX_SKILL_PLUGIN_DIRS) {
                        let Ok(ft) = entry.file_type() else {
                            continue;
                        };
                        if ft.is_symlink() || !ft.is_dir() {
                            continue;
                        }
                        let skills_dir = entry.path().join("skills");
                        if !skills_dir.is_symlink() && skills_dir.is_dir() {
                            plugin_dirs.push(skills_dir);
                        }
                    }
                    plugin_dirs.sort();
                    for dir in plugin_dirs {
                        roots.push((dir, "agy-plugin"));
                    }
                }
            }
        }

        let mut skills = Vec::new();
        let mut seen_names = HashSet::new();
        let mut seen_hashes = HashSet::new();
        let mut remaining_budget = MAX_SKILL_DISCOVERY_FILES;
        for (root, source) in roots {
            if remaining_budget == 0 {
                break;
            }
            collect_root(
                &root,
                source,
                &mut remaining_budget,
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

fn read_bounded_skill_file(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SKILL_FILE_READ_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn collect_root(
    root: &Path,
    source: &str,
    remaining_budget: &mut usize,
    skills: &mut Vec<Skill>,
    seen_names: &mut HashSet<String>,
    seen_hashes: &mut HashSet<String>,
) {
    if *remaining_budget == 0 || root.is_symlink() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let cap = (*remaining_budget).min(MAX_SKILL_ENTRIES_PER_ROOT);
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    for entry in entries.flatten().take(cap) {
        *remaining_budget = remaining_budget.saturating_sub(1);
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() || ft.is_file() {
            candidates.push((entry.path(), ft.is_dir()));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, is_dir) in candidates {
        if is_dir {
            let skill_md = path.join("SKILL.md");
            let dag_file = {
                let primary = path.join(COMPILED_SKILL_FILE);
                if primary.is_file() {
                    primary
                } else {
                    path.join("SKILL.json")
                }
            };
            let compiled =
                read_bounded_skill_file(&dag_file).and_then(|raw| parse_compiled_skill(&raw).ok());
            let fallback_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

            if let Some(raw) = read_bounded_skill_file(&skill_md) {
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
                let (compiled_skill, dag_path, dag_sha256) = match compiled {
                    Some((dag, dag_hash)) => (Some(dag), Some(dag_file), Some(dag_hash)),
                    None => (None, None, None),
                };
                skills.push(Skill {
                    name: parsed.name,
                    description: parsed.description,
                    body: parsed.body,
                    source: source.to_string(),
                    path: skill_md,
                    sha256: hash,
                    allowed_tools: parsed.allowed_tools,
                    compiled: compiled_skill,
                    dag_path,
                    dag_sha256,
                });
            } else if let Some((dag, dag_hash)) = compiled {
                let name = if dag.name.trim().is_empty() {
                    fallback_name.trim().to_string()
                } else {
                    dag.name.clone()
                };
                if name.is_empty() {
                    continue;
                }
                let name_key = name.to_ascii_lowercase();
                if seen_names.contains(&name_key) || seen_hashes.contains(&dag_hash) {
                    continue;
                }
                seen_names.insert(name_key);
                seen_hashes.insert(dag_hash.clone());
                skills.push(Skill {
                    name,
                    description: dag.description.clone(),
                    body: String::new(),
                    source: source.to_string(),
                    path: dag_file.clone(),
                    sha256: dag_hash.clone(),
                    allowed_tools: None,
                    compiled: Some(dag),
                    dag_path: Some(dag_file),
                    dag_sha256: Some(dag_hash),
                });
            }
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let fallback_name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
        let Some(raw) = read_bounded_skill_file(&path) else {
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
            path,
            sha256: hash,
            allowed_tools: parsed.allowed_tools,
            compiled: None,
            dag_path: None,
            dag_sha256: None,
        });
    }
}

struct ParsedSkill {
    name: String,
    description: String,
    body: String,
    allowed_tools: Option<String>,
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

fn split_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = trimmed.strip_prefix("---") else {
        return (None, trimmed);
    };
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    if let Some(end) = rest.find("\n---") {
        let frontmatter = &rest[..end];
        let after = &rest[end + 4..];
        let after = after.strip_prefix('\n').unwrap_or(after);
        (Some(frontmatter), after)
    } else {
        (None, trimmed)
    }
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: String,
    allowed_tools: Option<String>,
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
                let value = unquote(value);
                if !value.is_empty() {
                    out.allowed_tools = Some(value);
                }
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

fn unquote(value: &str) -> String {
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

    #[test]
    fn ambient_skill_discovery_is_bounded_and_skips_symlinks() {
        let root = crate::test_support::temp_dir("skills-bounded");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let claude_skills = home.join(".claude/skills");
        std::fs::create_dir_all(&claude_skills).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();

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
        // Add a symlinked skill directory; discovery must skip symlinks.
        let external = root.join("external-skill");
        std::fs::create_dir_all(&external).unwrap();
        std::fs::write(
            external.join("SKILL.md"),
            "---\nname: symlinked-secret\ndescription: should be skipped\n---\nSecret.\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, claude_skills.join("0000-symlinked-skill")).unwrap();

        let registry = SkillRegistry::discover(Some(&workspace), Some(&home));
        assert!(
            registry.len() <= MAX_SKILL_ENTRIES_PER_ROOT,
            "discovery exceeded per-root cap: {}",
            registry.len()
        );
        assert!(
            registry.get("symlinked-secret").is_none(),
            "symlinked skill directory must be skipped"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
