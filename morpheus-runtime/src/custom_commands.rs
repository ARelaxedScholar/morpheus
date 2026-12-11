//! OpenCode-style project commands: Markdown prompt templates invoked as
//! `/name args`.
//!
//! A command is a `.md` file with an optional `---` frontmatter block and a
//! body template. Invoking it expands the template and sends the result as an
//! ordinary prompt to whichever harness is active (the built-in loop or an
//! external CLI). Discovery and expansion are entirely in-process: no
//! subprocess, no daemon, and no new dependency.
//!
//! Discovery roots:
//!
//! * `<workspace>/.morpheus/commands/**/*.md` — only when the workspace is
//!   trusted (`morpheus trust`), because a cloned repository is untrusted input.
//! * `~/.config/morpheus/commands/**/*.md` — always.
//!
//! A nested path such as `review/deep.md` becomes the command `review:deep`.
//! Workspace commands override user commands with the same name.
//!
//! Expansion supports:
//!
//! * `$ARGUMENTS` — the raw argument string.
//! * `$1` through `$9` — shell-like positional tokens (single quotes, double
//!   quotes, and backslash escapes are respected; missing positions expand to
//!   the empty string).
//! * `@path` — include a file from inside the workspace as
//!   `[FILE <rel>]\n<contents>\n[/FILE]`.
//!
//! Substitution is single-pass. Placeholders inside an included file are not
//! expanded again, and `@` text that arrives through `$ARGUMENTS` is not
//! re-scanned. Included files are data, never templates.
//!
//! `!` blocks are deliberately **not** executed in v1. A command is a prompt
//! template, never a shell script; this keeps expansion in-process and free of
//! subprocesses.

use crate::error::{Result, RuntimeError};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Largest command file accepted by discovery.
pub const MAX_COMMAND_FILE_BYTES: usize = 128 * 1024;
/// Largest single file pulled in by an `@path` include.
pub const MAX_INCLUDE_FILE_BYTES: usize = 64 * 1024;
/// Total bytes all `@path` includes may add to one expansion.
pub const MAX_TOTAL_INCLUDE_BYTES: usize = 256 * 1024;
/// Hard cap on the expanded prompt sent to a harness, marker included.
pub const MAX_EXPANDED_PROMPT_BYTES: usize = 256 * 1024;

/// Marker appended once when expansion hits a cap. It is part of the 256 KiB
/// budget, so the final prompt never exceeds [`MAX_EXPANDED_PROMPT_BYTES`].
const TRUNCATION_MARKER: &str = "\n[truncated]";

/// One discovered project command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub body: String,
    pub source: PathBuf,
    pub workspace_scoped: bool,
}

/// Discover commands from the user config and (when trusted) the workspace.
///
/// `home` is the directory that contains `.config/morpheus/commands`.
pub fn discover(
    workspace: &Path,
    home: Option<&Path>,
    workspace_trusted: bool,
) -> Vec<CustomCommand> {
    let mut by_name: BTreeMap<String, CustomCommand> = BTreeMap::new();

    if let Some(home) = home {
        let root = home.join(".config").join("morpheus").join("commands");
        collect_root(&root, false, None, &mut by_name);
    }
    if workspace_trusted {
        let root = workspace.join(".morpheus").join("commands");
        collect_root(&root, true, Some(workspace), &mut by_name);
    }

    by_name.into_values().collect()
}

/// Look up a command by exact name.
pub fn find<'a>(cmds: &'a [CustomCommand], name: &str) -> Option<&'a CustomCommand> {
    let name = name.trim();
    cmds.iter().find(|command| command.name == name)
}

/// Expand a command body with `args` and `@file` includes.
pub fn expand(cmd: &CustomCommand, args: &str, workspace: &Path) -> Result<String> {
    let tokens = shell_tokens(args);
    let chars: Vec<char> = cmd.body.chars().collect();
    let mut out = String::with_capacity(cmd.body.len() + args.len());
    let mut included_total = 0usize;
    let mut index = 0usize;
    let mut truncated = false;

    while index < chars.len() {
        // Stop the moment the budget is exhausted rather than building an
        // arbitrarily large String and shrinking it at the end.
        if out.len() >= MAX_EXPANDED_PROMPT_BYTES {
            truncated = true;
            break;
        }
        let ch = chars[index];

        if ch == '$' {
            if starts_with_arguments(&chars, index + 1) {
                out.push_str(args);
                index += 1 + "ARGUMENTS".len();
                continue;
            }
            if let Some(digit) = chars.get(index + 1).and_then(|c| c.to_digit(10)) {
                if (1..=9).contains(&digit) {
                    if let Some(token) = tokens.get(digit as usize - 1) {
                        out.push_str(token);
                    }
                    index += 2;
                    continue;
                }
            }
            out.push('$');
            index += 1;
            continue;
        }

        if ch == '@' && is_token_boundary(chars.get(index.wrapping_sub(1)).copied()) {
            let start = index + 1;
            let mut token_end = start;
            while token_end < chars.len() && !chars[token_end].is_whitespace() {
                token_end += 1;
            }
            let mut path_end = token_end;
            while path_end > start && is_trailing_punctuation(chars[path_end - 1]) {
                path_end -= 1;
            }
            let raw_path: String = chars[start..path_end].iter().collect();
            if !raw_path.is_empty() {
                let block = include_file(&raw_path, workspace, &mut included_total)?;
                out.push_str(&block);
                index = path_end;
                continue;
            }
        }

        out.push(ch);
        index += 1;
    }

    if truncated || out.len() > MAX_EXPANDED_PROMPT_BYTES {
        let budget = MAX_EXPANDED_PROMPT_BYTES.saturating_sub(TRUNCATION_MARKER.len());
        if out.len() > budget {
            truncate_utf8(&mut out, budget);
        }
        out.push_str(TRUNCATION_MARKER);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

fn collect_root(
    root: &Path,
    workspace_scoped: bool,
    containment: Option<&Path>,
    out: &mut BTreeMap<String, CustomCommand>,
) {
    // A commands root that is itself a symlink is never trusted, even inside a
    // trusted workspace: following it would silently import an arbitrary tree.
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return;
    };
    if !canon_root.is_dir() {
        return;
    }
    if let Some(parent) = containment {
        let Ok(canon_parent) = std::fs::canonicalize(parent) else {
            return;
        };
        if !canon_root.starts_with(&canon_parent) {
            return;
        }
    }
    walk(&canon_root, &canon_root, workspace_scoped, out);
}

fn walk(
    dir: &Path,
    root: &Path,
    workspace_scoped: bool,
    out: &mut BTreeMap<String, CustomCommand>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Symlinked command directories and files could point outside the
        // discovery root; skip them rather than following the link.
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk(&path, root, workspace_scoped, out);
            continue;
        }
        if !meta.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        if meta.len() > MAX_COMMAND_FILE_BYTES as u64 {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&path) else {
            continue;
        };
        if !canon.starts_with(root) {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let Some(name) = command_name(relative) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&canon) else {
            continue;
        };
        let (frontmatter, body) = split_frontmatter(&raw);
        let fields = frontmatter.map(parse_frontmatter).unwrap_or_default();
        let description = fields
            .description
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| fallback_description(body));
        out.insert(
            name.clone(),
            CustomCommand {
                name,
                description,
                argument_hint: fields
                    .argument_hint
                    .filter(|value| !value.trim().is_empty()),
                body: body.to_string(),
                source: canon,
                workspace_scoped,
            },
        );
    }
}

fn command_name(relative: &Path) -> Option<String> {
    let relative = relative.with_extension("");
    let mut segments = Vec::new();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return None;
        };
        segments.push(part.to_str()?.to_string());
    }
    let name = segments.join(":");
    if name.is_empty()
        || name.contains("..")
        || name.chars().any(char::is_whitespace)
        || name
            .split(':')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    Some(name)
}

fn fallback_description(body: &str) -> String {
    for line in body.lines() {
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        return text.chars().take(60).collect();
    }
    "custom command".to_string()
}

// ---------------------------------------------------------------------------
// Frontmatter
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Frontmatter {
    description: Option<String>,
    argument_hint: Option<String>,
}

fn split_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (None, text);
    };
    if first.trim_end_matches(['\r', '\n']).trim() != "---" {
        return (None, text);
    }
    let frontmatter_start = first.len();
    let mut offset = frontmatter_start;
    for line in lines {
        if line.trim_end_matches(['\r', '\n']).trim() == "---" {
            let frontmatter = &text[frontmatter_start..offset];
            let body = &text[offset + line.len()..];
            return (Some(frontmatter), body);
        }
        offset += line.len();
    }
    // An opening delimiter without a closing one is treated as frontmatter
    // through EOF: never leak `---`/YAML into the description or the prompt
    // body.
    (Some(&text[frontmatter_start..]), "")
}

fn parse_frontmatter(raw: &str) -> Frontmatter {
    let mut out = Frontmatter::default();
    for line in raw.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = unquote(value);
        match key.trim() {
            "description" => out.description = Some(value),
            "argument-hint" | "argument_hint" => out.argument_hint = Some(value),
            _ => {}
        }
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

// ---------------------------------------------------------------------------
// Expansion helpers
// ---------------------------------------------------------------------------

fn starts_with_arguments(chars: &[char], start: usize) -> bool {
    const WORD: &[char] = &['A', 'R', 'G', 'U', 'M', 'E', 'N', 'T', 'S'];
    chars
        .get(start..start + WORD.len())
        .is_some_and(|slice| slice == WORD)
}

fn is_token_boundary(previous: Option<char>) -> bool {
    match previous {
        None => true,
        Some(ch) => ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | '"' | '\'' | '`' | '>'),
    }
}

fn is_trailing_punctuation(ch: char) -> bool {
    matches!(ch, ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '.')
}

/// Shell-like tokenization for `$1..$9`. Single quotes are literal, double
/// quotes group whitespace, and a backslash escapes the next character outside
/// single quotes.
fn shell_tokens(args: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in args.chars() {
        if escaped {
            current.push(ch);
            has_token = true;
            escaped = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            has_token = true;
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escaped = true,
                _ => current.push(ch),
            }
            has_token = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            ch if ch.is_whitespace() => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            _ => {
                current.push(ch);
                has_token = true;
            }
        }
    }
    if escaped {
        current.push('\\');
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

fn include_file(raw: &str, workspace: &Path, included_total: &mut usize) -> Result<String> {
    let relative = Path::new(raw);
    if relative.is_absolute() {
        return Err(RuntimeError::Adapter(format!(
            "@{raw}: absolute paths are not allowed; include a file inside the workspace"
        )));
    }
    if relative
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(RuntimeError::Adapter(format!(
            "@{raw}: `..` is not allowed; include a file inside the workspace"
        )));
    }
    // The include budget is spent: never canonicalize or open another file.
    // Render the same bounded block so the prompt shape stays predictable.
    if *included_total >= MAX_TOTAL_INCLUDE_BYTES {
        return Ok(format!("[FILE {raw}]{TRUNCATION_MARKER}\n[/FILE]"));
    }

    let root = std::fs::canonicalize(workspace).map_err(|error| {
        RuntimeError::Adapter(format!(
            "@{raw}: cannot resolve workspace {}: {error}",
            workspace.display()
        ))
    })?;
    let candidate = workspace.join(relative);
    let canonical = std::fs::canonicalize(&candidate).map_err(|error| {
        RuntimeError::Adapter(format!(
            "@{raw}: cannot read {}: {error}",
            candidate.display()
        ))
    })?;
    if !canonical.starts_with(&root) || !canonical.is_file() {
        return Err(RuntimeError::Adapter(format!(
            "@{raw}: resolves outside the workspace or is not a regular file"
        )));
    }

    let display_path = canonical
        .strip_prefix(&root)
        .unwrap_or(relative)
        .to_string_lossy()
        .replace('\\', "/");

    let mut bytes = Vec::new();
    std::fs::File::open(&canonical)
        .and_then(|file| {
            // Read four bytes past the cap so a multi-byte character ending at
            // the boundary can be validated before the content is clamped.
            file.take((MAX_INCLUDE_FILE_BYTES + 4) as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| {
            RuntimeError::Adapter(format!(
                "@{raw}: cannot read {}: {error}",
                canonical.display()
            ))
        })?;
    let file_truncated = bytes.len() > MAX_INCLUDE_FILE_BYTES;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text.to_string(),
        Err(error) if file_truncated && error.error_len().is_none() => {
            // `error_len() == None` is exactly a provably incomplete trailing
            // character cut by our read cap; drop only that tail. Any other
            // invalid byte stays a hard error.
            let valid_up_to = error.valid_up_to();
            std::str::from_utf8(&bytes[..valid_up_to])
                .map(str::to_string)
                .map_err(|_| RuntimeError::Adapter(format!("@{raw}: file is not valid UTF-8")))?
        }
        Err(_) => {
            return Err(RuntimeError::Adapter(format!(
                "@{raw}: file is not valid UTF-8"
            )));
        }
    };
    let (mut text, mut cut) = clamp_utf8_owned(text, MAX_INCLUDE_FILE_BYTES);
    cut |= file_truncated;

    let remaining = MAX_TOTAL_INCLUDE_BYTES.saturating_sub(*included_total);
    if text.len() > remaining {
        let (clamped, _) = clamp_utf8_owned(text, remaining);
        text = clamped;
        cut = true;
    }
    *included_total = included_total.saturating_add(text.len());

    let mut block = format!("[FILE {display_path}]\n{text}");
    if cut {
        block.push_str("\n[truncated]");
    }
    block.push_str("\n[/FILE]");
    Ok(block)
}

fn truncate_utf8(input: &mut String, max_bytes: usize) {
    let mut boundary = max_bytes.min(input.len());
    while boundary > 0 && !input.is_char_boundary(boundary) {
        boundary -= 1;
    }
    input.truncate(boundary);
}

fn clamp_utf8_owned(mut input: String, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !input.is_char_boundary(boundary) {
        boundary -= 1;
    }
    input.truncate(boundary);
    (input, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn command(body: &str) -> CustomCommand {
        CustomCommand {
            name: "test".into(),
            description: "test".into(),
            argument_hint: None,
            body: body.into(),
            source: PathBuf::from("test.md"),
            workspace_scoped: true,
        }
    }

    #[test]
    fn parses_frontmatter_and_body() {
        let root = temp_dir("commands-frontmatter");
        let workspace = root.join("workspace");
        write(
            &workspace.join(".morpheus/commands/review.md"),
            "---\ndescription: \"Review a diff\"\nargument-hint: '<path>'\nunknown: ignored\n---\n# Review\nLook at the diff.\n",
        );
        let cmds = discover(&workspace, None, true);
        assert_eq!(cmds.len(), 1);
        let command = &cmds[0];
        assert_eq!(command.name, "review");
        assert_eq!(command.description, "Review a diff");
        assert_eq!(command.argument_hint.as_deref(), Some("<path>"));
        assert_eq!(command.body, "# Review\nLook at the diff.\n");
        assert!(command.workspace_scoped);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn description_falls_back_to_first_non_heading_line() {
        let root = temp_dir("commands-description");
        let workspace = root.join("workspace");
        write(
            &workspace.join(".morpheus/commands/plain.md"),
            "# Title\n\nThis is the description that becomes the palette line and it is deliberately much longer than sixty characters.\n",
        );
        let cmds = discover(&workspace, None, true);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].description.chars().count(), 60);
        assert!(cmds[0].description.starts_with("This is the description"));

        write(
            &workspace.join(".morpheus/commands/empty.md"),
            "# Only a heading\n## Another heading\n",
        );
        let cmds = discover(&workspace, None, true);
        let empty = find(&cmds, "empty").unwrap();
        assert_eq!(empty.description, "custom command");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_paths_become_colon_names_and_sort_deterministically() {
        let root = temp_dir("commands-nested");
        let workspace = root.join("workspace");
        write(&workspace.join(".morpheus/commands/review/deep.md"), "deep");
        write(&workspace.join(".morpheus/commands/review.md"), "flat");
        write(&workspace.join(".morpheus/commands/alpha.md"), "alpha");
        write(&workspace.join(".morpheus/commands/bad name.md"), "bad");
        let cmds = discover(&workspace, None, true);
        let names: Vec<&str> = cmds.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "review", "review:deep"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_commands_override_user_commands() {
        let root = temp_dir("commands-override");
        let home = root.join("home");
        let workspace = root.join("workspace");
        write(
            &home.join(".config/morpheus/commands/review.md"),
            "user body",
        );
        write(
            &workspace.join(".morpheus/commands/review.md"),
            "workspace body",
        );

        let trusted = discover(&workspace, Some(&home), true);
        assert_eq!(trusted.len(), 1);
        assert_eq!(trusted[0].body, "workspace body");
        assert!(trusted[0].workspace_scoped);

        let untrusted = discover(&workspace, Some(&home), false);
        assert_eq!(untrusted.len(), 1);
        assert_eq!(untrusted[0].body, "user body");
        assert!(!untrusted[0].workspace_scoped);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_commands_are_trust_gated() {
        let root = temp_dir("commands-trust");
        let workspace = root.join("workspace");
        write(&workspace.join(".morpheus/commands/deploy.md"), "deploy");
        assert!(discover(&workspace, None, false).is_empty());
        assert_eq!(discover(&workspace, None, true).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn expands_arguments_and_positionals() {
        let cmd = command("all=$ARGUMENTS\none=$1 two=$2 nine=$9");
        let dir = temp_dir("commands-expand");
        let out = expand(&cmd, "\"hello world\" 'second arg' third\\ four", &dir).unwrap();
        assert_eq!(
            out,
            "all=\"hello world\" 'second arg' third\\ four\none=hello world two=second arg nine="
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn includes_workspace_files() {
        let root = temp_dir("commands-include");
        let workspace = root.join("workspace");
        write(&workspace.join("notes/a.txt"), "alpha\n");
        let cmd = command("context:\n@notes/a.txt\ndone");
        let out = expand(&cmd, "", &workspace).unwrap();
        assert_eq!(out, "context:\n[FILE notes/a.txt]\nalpha\n\n[/FILE]\ndone");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_absolute_parent_and_symlink_includes() {
        let root = temp_dir("commands-include-reject");
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        write(&outside.join("secret.txt"), "secret");

        let error = expand(&command("@/etc/passwd"), "", &workspace).unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error}");
        let error = expand(&command("@../outside/secret.txt"), "", &workspace).unwrap_err();
        assert!(error.to_string().contains(".."), "{error}");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("link.txt"))
                .unwrap();
            let error = expand(&command("@link.txt"), "", &workspace).unwrap_err();
            assert!(error.to_string().contains("outside"), "{error}");
        }

        // A missing file is a hard error too, never a silent drop.
        let error = expand(&command("@missing.txt"), "", &workspace).unwrap_err();
        assert!(error.to_string().contains("cannot read"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn caps_included_files_and_the_expanded_prompt() {
        let root = temp_dir("commands-caps");
        let workspace = root.join("workspace");
        let big = "x".repeat(MAX_INCLUDE_FILE_BYTES + 1024);
        write(&workspace.join("big.txt"), &big);
        let out = expand(&command("@big.txt"), "", &workspace).unwrap();
        assert!(out.contains("[truncated]"), "per-file cap marker");

        // The byte cap may land inside a multi-byte character; that must clamp
        // cleanly instead of reporting the file as invalid UTF-8.
        let multibyte = "€".repeat(MAX_INCLUDE_FILE_BYTES / 3 + 100);
        write(&workspace.join("utf8.txt"), &multibyte);
        let out = expand(&command("@utf8.txt"), "", &workspace).unwrap();
        assert!(out.contains("[truncated]"), "multibyte cap marker");

        // A body just under the file cap plus huge arguments must still clamp
        // the final prompt at the 256 KiB boundary.
        let body = format!("{}$ARGUMENTS", "y".repeat(MAX_COMMAND_FILE_BYTES - 64));
        write(&workspace.join(".morpheus/commands/huge.md"), &body);
        let cmds = discover(&workspace, None, true);
        let huge = find(&cmds, "huge").unwrap();
        let args = "z".repeat(MAX_EXPANDED_PROMPT_BYTES);
        let out = expand(huge, &args, &workspace).unwrap();
        assert!(out.ends_with("[truncated]"), "final prompt cap marker");
        assert!(
            out.len() <= MAX_EXPANDED_PROMPT_BYTES,
            "marker is inside the cap: {}",
            out.len()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_command_files_over_128_kib() {
        let root = temp_dir("commands-large-file");
        let workspace = root.join("workspace");
        let body = "x".repeat(MAX_COMMAND_FILE_BYTES + 1);
        write(&workspace.join(".morpheus/commands/large.md"), &body);
        assert!(discover(&workspace, None, true).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unclosed_frontmatter_is_parsed_to_eof_not_leaked_into_the_body() {
        let root = temp_dir("commands-unclosed");
        let workspace = root.join("workspace");
        write(
            &workspace.join(".morpheus/commands/unclosed.md"),
            "---\ndescription: Still a command\nbody: yaml\n",
        );
        let cmds = discover(&workspace, None, true);
        let cmd = find(&cmds, "unclosed").unwrap();
        assert_eq!(cmd.description, "Still a command");
        assert!(cmd.body.is_empty(), "{:?}", cmd.body);
        assert!(!cmd.body.contains("---"));
        assert!(!cmd.body.contains("body: yaml"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn included_files_are_not_re_expanded() {
        let root = temp_dir("commands-include-literal");
        let workspace = root.join("workspace");
        write(
            &workspace.join("notes.txt"),
            "literal $1 and @other.txt stay text\n",
        );
        write(&workspace.join("other.txt"), "must not be included\n");
        let out = expand(&command("@notes.txt"), "argument", &workspace).unwrap();
        assert!(out.contains("literal $1 and @other.txt stay text"));
        assert!(!out.contains("[FILE other.txt]"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_roots_files_and_directories_are_skipped() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("commands-symlink-discovery");
        let outside = root.join("outside");
        write(&outside.join("outside.md"), "outside");
        write(&outside.join("dir/nested.md"), "nested outside");

        // A workspace commands root that is a symlink is not trusted.
        let workspace_root_link = root.join("ws-root-link");
        std::fs::create_dir_all(workspace_root_link.join(".morpheus")).unwrap();
        symlink(&outside, workspace_root_link.join(".morpheus/commands")).unwrap();
        assert!(discover(&workspace_root_link, None, true).is_empty());

        // The user commands root is held to the same rule.
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".config/morpheus")).unwrap();
        symlink(&outside, home.join(".config/morpheus/commands")).unwrap();
        let plain_workspace = root.join("plain-workspace");
        std::fs::create_dir_all(&plain_workspace).unwrap();
        assert!(discover(&plain_workspace, Some(&home), false).is_empty());

        // Symlinked files and directories inside an otherwise valid root are
        // skipped rather than followed.
        let workspace = root.join("ws-entries");
        let commands = workspace.join(".morpheus/commands");
        std::fs::create_dir_all(&commands).unwrap();
        write(&commands.join("real.md"), "real");
        symlink(outside.join("outside.md"), commands.join("link.md")).unwrap();
        symlink(outside.join("dir"), commands.join("linkdir")).unwrap();
        let cmds = discover(&workspace, None, true);
        let names: Vec<&str> = cmds.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(names, vec!["real"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directory_include_is_rejected() {
        let root = temp_dir("commands-symlink-dir-include");
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        write(&outside.join("dir/x.txt"), "secret");
        std::fs::create_dir_all(&workspace).unwrap();
        std::os::unix::fs::symlink(outside.join("dir"), workspace.join("linkdir")).unwrap();

        let error = expand(&command("@linkdir/x.txt"), "", &workspace).unwrap_err();
        assert!(error.to_string().contains("outside"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn include_utf8_boundary_handling_is_precise() {
        let root = temp_dir("commands-include-utf8");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        // A valid multi-byte character that straddles the 64 KiB cap is dropped
        // cleanly by clamping on a char boundary.
        let mut split = vec![b'a'; MAX_INCLUDE_FILE_BYTES - 1];
        split.extend_from_slice("€".as_bytes());
        split.push(b'b');
        std::fs::write(workspace.join("split.txt"), &split).unwrap();
        let out = expand(&command("@split.txt"), "", &workspace).unwrap();
        assert!(out.contains("[FILE split.txt]"), "{out}");
        assert!(out.contains("[truncated]"));
        assert!(!out.contains('\u{fffd}'));

        // An invalid byte at the boundary is a hard error, not a truncation.
        let mut invalid = vec![b'a'; MAX_INCLUDE_FILE_BYTES - 1];
        invalid.push(0xFF);
        invalid.extend_from_slice(b"tail");
        std::fs::write(workspace.join("invalid.bin"), &invalid).unwrap();
        let error = expand(&command("@invalid.bin"), "", &workspace).unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");

        // A plainly non-UTF-8 file is also an error.
        std::fs::write(workspace.join("bad.bin"), [0xFF, 0xFE, 0x00]).unwrap();
        let error = expand(&command("@bad.bin"), "", &workspace).unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn expansion_caps_early_and_skips_spent_include_budget() {
        let root = temp_dir("commands-cap-early");
        let workspace = root.join("workspace");
        let chunk = "x".repeat(MAX_INCLUDE_FILE_BYTES);
        for index in 0..6 {
            write(&workspace.join(format!("f{index}.txt")), &chunk);
        }
        let mut body = String::new();
        for index in 0..2000 {
            body.push_str(&format!("$1 @f{}.txt\n", index % 6));
        }
        let args = "q".repeat(512);
        let started = std::time::Instant::now();
        let out = expand(&command(&body), &args, &workspace).unwrap();
        let elapsed = started.elapsed();
        assert!(out.len() <= MAX_EXPANDED_PROMPT_BYTES, "{}", out.len());
        assert!(out.ends_with(TRUNCATION_MARKER));
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");

        // Once the total include budget is spent, a missing path must not even
        // be opened: the bounded block is returned instead of an I/O error.
        let mut spent = MAX_TOTAL_INCLUDE_BYTES;
        let block = include_file("definitely-missing.txt", &workspace, &mut spent).unwrap();
        assert!(block.contains("[truncated]"), "{block}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn incremental_cap_stops_a_128_kib_body_with_128_kib_args() {
        let dir = temp_dir("commands-incremental-cap");
        let mut body = String::new();
        while body.len() < MAX_COMMAND_FILE_BYTES - 8 {
            body.push_str("$1 ");
        }
        let args = "a".repeat(128 * 1024);
        let started = std::time::Instant::now();
        let out = expand(&command(&body), &args, &dir).unwrap();
        let elapsed = started.elapsed();
        assert!(out.len() <= MAX_EXPANDED_PROMPT_BYTES, "{}", out.len());
        assert!(out.ends_with(TRUNCATION_MARKER));
        // Without the per-iteration check this would expand ~40k positions and
        // allocate gigabytes before the final clamp.
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn include_incomplete_tail_at_the_read_boundary_is_dropped() {
        let root = temp_dir("commands-include-incomplete-tail");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        // The read cap is MAX + 4. Start a 3-byte character at MAX + 3 so the
        // read sees only its first byte, and keep the file longer than the read
        // cap so `error_len() == None` is the truncation, not bad input.
        let mut content = vec![b'a'; MAX_INCLUDE_FILE_BYTES + 3];
        content.extend_from_slice("€".as_bytes());
        content.extend_from_slice(b"tail after the read boundary");
        std::fs::write(workspace.join("split-at-read.txt"), &content).unwrap();
        let out = expand(&command("@split-at-read.txt"), "", &workspace).unwrap();
        assert!(out.contains("[FILE split-at-read.txt]"), "{out}");
        assert!(out.contains("[truncated]"));
        assert!(!out.contains('\u{fffd}'));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shell_blocks_are_not_executed() {
        let dir = temp_dir("commands-no-shell");
        let out = expand(&command("!echo pwned\nkeep me"), "", &dir).unwrap();
        assert_eq!(out, "!echo pwned\nkeep me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_is_exact() {
        let cmds = vec![
            command("a"),
            CustomCommand {
                name: "review:deep".into(),
                ..command("b")
            },
        ];
        assert!(find(&cmds, "review").is_none());
        assert_eq!(find(&cmds, "review:deep").unwrap().body, "b");
    }
}
