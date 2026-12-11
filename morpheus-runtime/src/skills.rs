//! Cross-harness skill discovery.
//!
//! Every supported harness uses the same Anthropic "Agent Skills" shape: a
//! directory with `SKILL.md` (YAML frontmatter + markdown body), plus an
//! optional `references/` and `scripts/` tree. Pi also has flat `*.md` files.
//! Morpheus reads every harness's roots once so the built-in loop can list and
//! load a skill that belongs to another harness.

use crate::hash::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Load a skill body up to this many bytes; larger bodies are clamped.
pub const MAX_SKILL_BODY_BYTES: usize = 256 * 1024;
/// Cap on a skill body injected into a native prompt.
pub const MAX_INJECTED_SKILL_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

impl Skill {
    /// Prompt preamble used when a native harness borrows this skill. The body
    /// is clamped so one skill cannot consume the whole context window.
    pub fn prompt_block(&self) -> String {
        let mut body = self.body.trim().to_string();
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
            if let Ok(entries) = std::fs::read_dir(&plugins) {
                let mut plugin_dirs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|entry| entry.path().join("skills"))
                    .filter(|path| path.is_dir())
                    .collect();
                plugin_dirs.sort();
                for dir in plugin_dirs {
                    roots.push((dir, "agy-plugin"));
                }
            }
        }

        let mut skills = Vec::new();
        let mut seen_names = HashSet::new();
        let mut seen_hashes = HashSet::new();
        for (root, source) in roots {
            collect_root(
                &root,
                source,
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
                format!("{} [{}] · {description}", skill.name, skill.source)
            })
            .collect()
    }
}

fn collect_root(
    root: &Path,
    source: &str,
    skills: &mut Vec<Skill>,
    seen_names: &mut HashSet<String>,
    seen_hashes: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let candidate = if path.is_dir() {
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            Some((
                skill_md,
                path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            ))
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            Some((
                path.clone(),
                path.file_stem().and_then(|n| n.to_str()).unwrap_or(""),
            ))
        } else {
            None
        };
        let Some((file, fallback_name)) = candidate else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&file) else {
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
            path: file,
            sha256: hash,
            allowed_tools: parsed.allowed_tools,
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
}
