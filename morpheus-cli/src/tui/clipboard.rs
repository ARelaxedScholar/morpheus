//! Cross-platform clipboard helpers (pbcopy, wl-copy, xclip, xsel, and OSC 52
//! with tmux DCS passthrough) plus image attachment paste/path utilities.

use super::AttachedImage;
use morpheus_runtime::{
    detect_image_media_type, encode_base64, image_extension_for_mime, MAX_IMAGE_ATTACHMENT_BYTES,
};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Conservative raw-byte cap for OSC 52 clipboard writes (many terminals drop >100 KiB).
pub(super) const MAX_OSC52_RAW_BYTES: usize = 100 * 1024;

pub(super) fn osc52_sequence(text: &str, in_tmux: bool) -> Result<String, String> {
    if text.len() > MAX_OSC52_RAW_BYTES {
        return Err(format!(
            "selection too large for OSC 52 clipboard ({} bytes > {} byte limit); use /export",
            text.len(),
            MAX_OSC52_RAW_BYTES
        ));
    }
    let encoded = encode_base64(text.as_bytes());
    if in_tmux {
        Ok(format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\"))
    } else {
        Ok(format!("\x1b]52;c;{encoded}\x07"))
    }
}

pub(super) fn is_remote_ssh_without_display() -> bool {
    let in_ssh = ["SSH_TTY", "SSH_CONNECTION", "SSH_CLIENT"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()));
    if !in_ssh {
        return false;
    }
    let has_display = ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()));
    !has_display
}

pub(super) fn write_osc52_clipboard(text: &str) -> Result<&'static str, String> {
    if !io::stdout().is_terminal() {
        return Err("stdout is not a terminal for OSC 52 clipboard".into());
    }
    let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    let seq = osc52_sequence(text, in_tmux)?;
    let mut stdout = io::stdout();
    stdout
        .write_all(seq.as_bytes())
        .and_then(|_| stdout.flush())
        .map_err(|err| format!("OSC 52 clipboard write failed: {err}"))?;
    Ok(if in_tmux { "osc52 (tmux)" } else { "osc52" })
}

pub(super) fn clipboard_commands(
    wayland: bool,
    macos: bool,
) -> [(&'static str, &'static [&'static str], &'static str); 4] {
    if macos {
        [
            ("pbcopy", &[][..], "pbcopy"),
            ("wl-copy", &[][..], "wl-copy"),
            ("xclip", &["-selection", "clipboard"][..], "xclip"),
            ("xsel", &["--clipboard", "--input"][..], "xsel"),
        ]
    } else if wayland {
        [
            ("wl-copy", &[][..], "wl-copy"),
            ("xclip", &["-selection", "clipboard"][..], "xclip"),
            ("xsel", &["--clipboard", "--input"][..], "xsel"),
            ("pbcopy", &[][..], "pbcopy"),
        ]
    } else {
        [
            ("xclip", &["-selection", "clipboard"][..], "xclip"),
            ("xsel", &["--clipboard", "--input"][..], "xsel"),
            ("wl-copy", &[][..], "wl-copy"),
            ("pbcopy", &[][..], "pbcopy"),
        ]
    }
}

pub(super) fn copy_to_clipboard(text: &str) -> Result<&'static str, String> {
    if is_remote_ssh_without_display() {
        if let Ok(label) = write_osc52_clipboard(text) {
            return Ok(label);
        }
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    for (cmd, args, label) in clipboard_commands(wayland, cfg!(target_os = "macos")) {
        if let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let written = child
                .stdin
                .take()
                .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
            if child.wait().is_ok_and(|s| s.success()) && written {
                return Ok(label);
            }
        }
    }
    write_osc52_clipboard(text).map_err(|osc_err| {
        format!("no clipboard tool found (install pbcopy, wl-copy, xclip, or xsel; {osc_err})")
    })
}

pub(super) const CLIPBOARD_IMAGE_MIMES: &[&str] =
    &["image/png", "image/jpeg", "image/webp", "image/gif"];

pub(super) fn pick_supported_image_mime(types_output: &str) -> Option<&'static str> {
    let offered: Vec<&str> = types_output.lines().map(str::trim).collect();
    CLIPBOARD_IMAGE_MIMES
        .iter()
        .copied()
        .find(|mime| offered.iter().any(|o| o.eq_ignore_ascii_case(mime)))
}

pub(super) fn try_wl_paste_image() -> Result<Option<(String, Vec<u8>)>, bool> {
    let Ok(list) = Command::new("wl-paste")
        .arg("--list-types")
        .stdin(Stdio::null())
        .output()
    else {
        return Err(false);
    };
    if !list.status.success() {
        return Ok(None);
    }
    let offered = String::from_utf8_lossy(&list.stdout);
    let Some(mime) = pick_supported_image_mime(&offered) else {
        return Ok(None);
    };
    let Ok(data) = Command::new("wl-paste")
        .args(["--type", mime])
        .stdin(Stdio::null())
        .output()
    else {
        return Ok(None);
    };
    if !data.status.success() || data.stdout.is_empty() {
        return Ok(None);
    }
    let actual_mime = detect_image_media_type(&data.stdout).unwrap_or(mime);
    Ok(Some((actual_mime.to_string(), data.stdout)))
}

pub(super) fn try_xclip_image() -> Result<Option<(String, Vec<u8>)>, bool> {
    let Ok(list) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .stdin(Stdio::null())
        .output()
    else {
        return Err(false);
    };
    if !list.status.success() {
        return Ok(None);
    }
    let offered = String::from_utf8_lossy(&list.stdout);
    let Some(mime) = pick_supported_image_mime(&offered) else {
        return Ok(None);
    };
    let Ok(data) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", mime, "-o"])
        .stdin(Stdio::null())
        .output()
    else {
        return Ok(None);
    };
    if !data.status.success() || data.stdout.is_empty() {
        return Ok(None);
    }
    let actual_mime = detect_image_media_type(&data.stdout).unwrap_or(mime);
    Ok(Some((actual_mime.to_string(), data.stdout)))
}

pub(super) fn try_pngpaste_image() -> Result<Option<(String, Vec<u8>)>, bool> {
    let Ok(data) = Command::new("pngpaste")
        .arg("-")
        .stdin(Stdio::null())
        .output()
    else {
        return Err(false);
    };
    if !data.status.success() || data.stdout.is_empty() {
        return Ok(None);
    }
    let Some(mime) = detect_image_media_type(&data.stdout) else {
        return Ok(None);
    };
    Ok(Some((mime.to_string(), data.stdout)))
}

pub(super) type ClipboardImageAttempt = fn() -> Result<Option<(String, Vec<u8>)>, bool>;

pub(super) fn read_clipboard_image() -> Result<Option<(String, Vec<u8>)>, String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let mut any_tool_found = false;

    let attempts: [ClipboardImageAttempt; 3] = if wayland {
        [try_wl_paste_image, try_xclip_image, try_pngpaste_image]
    } else {
        [try_xclip_image, try_wl_paste_image, try_pngpaste_image]
    };

    for attempt in attempts {
        match attempt() {
            Ok(Some((mime, bytes))) => {
                if bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
                    return Err(format!(
                        "clipboard image is too large ({} > {} max)",
                        format_image_bytes(bytes.len()),
                        format_image_bytes(MAX_IMAGE_ATTACHMENT_BYTES),
                    ));
                }
                return Ok(Some((mime, bytes)));
            }
            Ok(None) => {
                any_tool_found = true;
            }
            Err(_) => {}
        }
    }

    if any_tool_found {
        Ok(None)
    } else {
        Err("no clipboard image tool found (install wl-clipboard, xclip, or pngpaste)".into())
    }
}

pub(super) fn read_clipboard_text() -> Option<String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let commands: &[(&str, &[&str])] = if wayland {
        &[
            ("wl-paste", &["--no-newline", "--type", "text/plain"]),
            ("wl-paste", &["--no-newline"]),
            ("xclip", &["-selection", "clipboard", "-o"]),
            ("xsel", &["--clipboard", "--output"]),
            ("pbpaste", &[]),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard", "-o"]),
            ("xsel", &["--clipboard", "--output"]),
            ("wl-paste", &["--no-newline"]),
            ("pbpaste", &[]),
        ]
    };
    for (cmd, args) in commands {
        if let Ok(out) = Command::new(cmd).args(*args).stdin(Stdio::null()).output() {
            if out.status.success() {
                if let Ok(text) = String::from_utf8(out.stdout) {
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }
    None
}

pub(super) fn persist_clipboard_image(
    state_dir: &std::path::Path,
    media_type: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let dir = state_dir.join("attachments");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create attachments dir {}: {e}", dir.display()))?;
    let hash = morpheus_runtime::sha256_hex(bytes);
    let short = &hash[..hash.len().min(16)];
    let ext = image_extension_for_mime(media_type);
    let path = dir.join(format!("clip-{short}.{ext}"));
    if !path.exists() {
        std::fs::write(&path, bytes)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

pub(super) fn format_image_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(super) fn percent_decode_uri_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn unescape_shell_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        return percent_decode_uri_path(path_part);
    }
    // Unescape backslash-escaped spaces/chars from terminal drag-and-drop.
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) fn resolve_user_path(raw: &str, cwd: &std::path::Path) -> Option<PathBuf> {
    let cleaned = unescape_shell_path(raw);
    if cleaned.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = cleaned.strip_prefix("~/") {
        std::env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| PathBuf::from(&cleaned))
    } else {
        let p = PathBuf::from(&cleaned);
        if p.is_absolute() {
            p
        } else {
            cwd.join(p)
        }
    };
    if expanded.is_file() {
        Some(expanded)
    } else {
        None
    }
}

pub(super) fn has_image_extension(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            )
        })
        .unwrap_or(false)
}

pub(super) fn split_dragged_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            current.push('\\');
            current.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            current.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' | '"' => {
                quote = Some(ch);
                current.push(ch);
            }
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

pub(super) fn extract_pasted_image_paths(raw: &str, cwd: &std::path::Path) -> Option<Vec<PathBuf>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // First try treating the whole trimmed string as one path (handles unescaped spaces).
    if !trimmed.contains('\n') {
        if let Some(path) = resolve_user_path(trimmed, cwd) {
            if has_image_extension(&path) {
                return Some(vec![path]);
            }
        }
    }
    // Next try newline-separated paths (e.g. file manager copy / text/uri-list).
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.len() > 1 {
        let mut paths = Vec::with_capacity(lines.len());
        let mut all_images = true;
        for line in &lines {
            if let Some(path) = resolve_user_path(line, cwd) {
                if has_image_extension(&path) {
                    paths.push(path);
                    continue;
                }
            }
            all_images = false;
            break;
        }
        if all_images && !paths.is_empty() {
            return Some(paths);
        }
    }
    // Finally try shell-tokenized multi-file drag-and-drop on a single line.
    let tokens = split_dragged_tokens(trimmed);
    if tokens.is_empty() {
        return None;
    }
    let mut paths = Vec::with_capacity(tokens.len());
    for token in &tokens {
        let path = resolve_user_path(token, cwd)?;
        if !has_image_extension(&path) {
            return None;
        }
        paths.push(path);
    }
    Some(paths)
}

pub(super) fn append_image_file_refs(prompt: &str, images: &[AttachedImage]) -> String {
    if images.is_empty() {
        return prompt.to_string();
    }
    let refs: Vec<String> = images
        .iter()
        .map(|img| format!("[Attached image: {}]", img.path.display()))
        .collect();
    if prompt.trim().is_empty() {
        refs.join("\n")
    } else {
        format!("{}\n\n{}", prompt.trim_end(), refs.join("\n"))
    }
}
