//! Adapter tiers and the harness registry.
//!
//! Two explicit tiers, never mixed:
//!
//! - `WireOverlay`: full deterministic `shape(request)` / `observe(response)`.
//! - `NativeCli`: official headless interfaces only. Morpheus builds and runs
//!   the documented command; it never intercepts or rewrites the transport.
//!
//! Every delivery decision is made by the verified
//! `DefaultSightPolicy::evaluate_sight` before any payload leaves or is
//! returned.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use crate::ledger::{ElidedRef, LedgerRow, PolicySnapshot, RouteRef, ShapeAccounting, SightLedger};
use crate::memory::MemoryStore;
use crate::profiles::{PROMPT_SECTIONS, TOOLSETS};
use morpheus_core::{
    AdapterCapabilities, AdapterTier, BudgetMeterMode, DefaultSightPolicy, EdgMode, FreehandMode,
    Grant, ModelTier, PolicyAxes, ReceiptsMode, RefusalReason, ShapedMetrics, SightPolicy,
    SightRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

/// Receipts larger than this are elided to handles when handle mode is active.
pub const RECEIPT_ELISION_THRESHOLD_BYTES: usize = 1024;

/// Hard per-line byte ceiling when reading untrusted native CLI stdout streams.
/// Any excess bytes before `\n`/EOF are drained without buffering.
const MAX_NATIVE_CLI_LINE_BYTES: usize = 64 * 1024;
/// Hard total byte ceiling on collected native CLI stdout.
const MAX_NATIVE_CLI_STDOUT_BYTES: usize = 4 * 1024 * 1024;
/// Hard total byte ceiling on collected native CLI stderr.
const MAX_NATIVE_CLI_STDERR_BYTES: usize = 256 * 1024;
/// Bounded channel capacity between the stdout reader thread and consumer loop.
const NATIVE_CLI_LINE_CHANNEL_CAP: usize = 256;

/// How much tool authority Morpheus grants a wrapped harness.
///
/// The posture is translated into each harness's *own* documented flag (never a
/// re-implemented policy). ACP harnesses additionally receive a client-side
/// answer for `session/request_permission`: `Ask` surfaces the card in the TUI,
/// `Allow` selects the first allow option automatically, and `Reject` refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionPosture {
    /// Read-only / no-approval work only. Anything that would need approval is
    /// refused.
    Reject,
    /// Let the harness run what its own policy allows without a prompt. The TUI
    /// shows ACP requests as a card; native CLIs have no prompt bridge, so
    /// their gated calls fail closed.
    #[default]
    Ask,
    /// Pre-approve everything: ACP answers the first allow option and native
    /// CLIs receive their documented bypass flag. This is YOLO authority — pair
    /// it with an external sandbox before relying on it. An `ask` question is
    /// not an approval, so interactive clients (the TUI) still surface it to
    /// the operator instead of inventing an answer.
    Allow,
}

impl PermissionPosture {
    /// Accept the CLI spelling and the common aliases.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "reject" | "safe" | "read-only" | "readonly" => Some(Self::Reject),
            "ask" | "manual" => Some(Self::Ask),
            "allow" | "yolo" | "bypass" => Some(Self::Allow),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Reject => "reject",
            Self::Ask => "ask",
            Self::Allow => "allow",
        }
    }

    pub fn permits_everything(self) -> bool {
        self == Self::Allow
    }
}

/// Documented permission flags for a native CLI harness under `posture`.
///
/// `Ask` deliberately stays close to the harness default: Morpheus has no
/// out-of-band prompt bridge for a non-interactive CLI, so it at least prevents
/// a prompt that nobody can answer (Claude `--permission-prompts none`, Codex
/// `-c approval_policy="never"`).
pub fn cli_permission_args(harness: &str, posture: PermissionPosture) -> &'static [&'static str] {
    use PermissionPosture::{Allow, Ask, Reject};
    match (harness, posture) {
        ("reasonix", Reject) => &["--permission-mode", "read-only"],
        ("reasonix", Allow) => &["--permission-mode", "bypassPermissions"],
        ("claude", Reject) => &[
            "--permission-mode",
            "dontAsk",
            "--permission-prompts",
            "none",
        ],
        ("claude", Ask) => &["--permission-prompts", "none"],
        ("claude", Allow) => &["--dangerously-skip-permissions"],
        ("codex", Reject) => &["--sandbox", "read-only", "-c", "approval_policy=\"never\""],
        ("codex", Ask) => &["-c", "approval_policy=\"never\""],
        ("codex", Allow) => &["--dangerously-bypass-approvals-and-sandbox"],
        ("opencode", Allow) => &["--auto"],
        _ => &[],
    }
}

/// Documented permission flags for an ACP harness (`reasonix acp`, `agy acp`).
pub fn acp_permission_args(harness: &str, posture: PermissionPosture) -> &'static [&'static str] {
    use PermissionPosture::{Allow, Ask, Reject};
    match (harness, posture) {
        ("reasonix", Reject) => &["-permission-mode", "read-only"],
        ("reasonix", Ask | Allow) => &["-permission-mode", "auto"],
        ("agy", Allow) => &["--dangerously-skip-permissions"],
        _ => &[],
    }
}

/// Native read-only filesystem tools for a harness that documents a tool
/// allowlist, in the harness's own vocabulary.
///
/// A native `file` grant is read *and* write, so a shell-less read-only role
/// (the orchestrator/planner) cannot be narrowed by naming a `file` toolset:
/// it must be given the harness's read tools by name. Harnesses with no
/// documented allowlist return an empty list; Morpheus never emulates a flag
/// the CLI does not have.
pub fn read_only_native_tools(harness: &str) -> &'static [&'static str] {
    match harness {
        // Claude Code permission-rule names.
        "claude" => &["Read", "Grep", "Glob", "LS"],
        // reasonix's built-in tool names (`read_file/write_file/edit_file/
        // move_file/bash/ls/glob/grep`). Claude-style aliases are accepted but
        // the native names are the documented allowlist vocabulary.
        "reasonix" => &["read_file", "ls", "glob", "grep"],
        // pi's documented tool names (`--tools`).
        "pi" | "omp" => &["read", "grep", "find", "ls"],
        _ => &[],
    }
}

/// True when `harness` has a documented native read-only mode that Morpheus
/// can select, so a planner/reviewer role can be made unable to write.
///
/// The supported set is the built-in loop (`morpheus`, including the
/// `builtin` alias) and the wrapped harnesses with an official switch:
/// `claude --permission-mode plan`, `codex --sandbox read-only`,
/// `opencode --agent plan`, and `reasonix --permission-mode read-only`.
///
/// `pi`, `agy` and custom manifests expose no such mode; callers must refuse
/// `--read-only` for them instead of pretending the flag is enforced.
pub fn supports_native_read_only(harness: &str) -> bool {
    harness_spec(harness).is_some_and(|spec| {
        matches!(
            spec.name,
            "morpheus" | "claude" | "codex" | "opencode" | "reasonix"
        )
    })
}

/// True when `harness` documents an official CLI JSON-schema structured-output
/// flag that Morpheus can pass without inventing transport flags:
/// `claude --json-schema <json>` and `codex --output-schema <file>`.
///
/// Harnesses without a documented schema flag (`pi`, `opencode`, `reasonix`,
/// `agy`, `morpheus`, `hashmal-py`, custom manifests) return `false`.
pub fn supports_native_structured_output(harness: &str) -> bool {
    harness_spec(harness).is_some_and(|spec| matches!(spec.name, "claude" | "codex"))
}

/// True when `harness` documents a native session-resume CLI interface that
/// Morpheus can drive for interrupt/resume steering (`claude --resume`,
/// `codex exec resume`, `pi --session-id`, `opencode --session`).
///
/// Harnesses without a documented CLI session-resume flag (`reasonix`, `agy`,
/// `hashmal-py`, `morpheus`, unknown/custom harnesses) return `false`.
pub fn supports_interrupt_resume_steering(harness: &str) -> bool {
    harness_spec(harness)
        .is_some_and(|spec| matches!(spec.name, "claude" | "codex" | "pi" | "omp" | "opencode"))
}

/// True when `harness` supports native image delivery through Morpheus
/// (`morpheus` built-in multimodal wire, `claude --input-format stream-json`,
/// `codex --image`, `opencode --file`, `pi @<path>`).
pub fn supports_native_images(harness: &str) -> bool {
    harness_spec(harness).is_some_and(|spec| {
        matches!(
            spec.name,
            "morpheus" | "claude" | "codex" | "opencode" | "pi" | "omp"
        )
    })
}

static ATTACHMENT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A content-addressed image attachment materialized safely to disk under
/// `<state_dir>/attachments/<sha256>.<ext>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedImage {
    pub path: PathBuf,
    pub media_type: String,
    pub sha256: String,
    pub bytes: usize,
}

fn safe_image_extension_for_mime(media_type: &str) -> Option<(&'static str, &'static str)> {
    match media_type.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Some(("image/jpeg", "jpg")),
        "image/webp" => Some(("image/webp", "webp")),
        "image/gif" => Some(("image/gif", "gif")),
        _ => None,
    }
}

/// Materialize [`crate::providers::ImagePart`]s to content-addressed files under
/// `<state_dir>/attachments/<sha256>.<ext>` with strict MIME-to-extension
/// validation (`png|jpg|webp|gif`), bounded size, atomic writes, and
/// deterministic deduplication.
pub fn materialize_image_attachments(
    state_dir: &Path,
    images: &[crate::providers::ImagePart],
) -> Result<Vec<MaterializedImage>> {
    if images.is_empty() {
        return Ok(Vec::new());
    }

    let attachments_dir = state_dir.join("attachments");
    std::fs::create_dir_all(&attachments_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&attachments_dir, std::fs::Permissions::from_mode(0o700));
    }

    let mut out = Vec::with_capacity(images.len());
    for (idx, image) in images.iter().enumerate() {
        let bytes = crate::providers::decode_base64(&image.base64_data).ok_or_else(|| {
            RuntimeError::Adapter(format!("image attachment #{idx} has invalid base64 data"))
        })?;
        if bytes.is_empty() {
            return Err(RuntimeError::Adapter(format!(
                "image attachment #{idx} is empty"
            )));
        }
        if bytes.len() > crate::providers::MAX_IMAGE_ATTACHMENT_BYTES {
            return Err(RuntimeError::Adapter(format!(
                "image attachment #{idx} is {} bytes (max {} bytes)",
                bytes.len(),
                crate::providers::MAX_IMAGE_ATTACHMENT_BYTES
            )));
        }

        let declared = image.media_type.trim();
        let (canonical_mime, ext) = if declared.is_empty() {
            let detected = crate::providers::detect_image_media_type(&bytes).ok_or_else(|| {
                RuntimeError::Adapter(format!(
                    "image attachment #{idx} has empty MIME type and unrecognized magic bytes"
                ))
            })?;
            safe_image_extension_for_mime(detected).ok_or_else(|| {
                RuntimeError::Adapter(format!(
                    "image attachment #{idx} has unsupported image MIME type {detected:?}"
                ))
            })?
        } else {
            safe_image_extension_for_mime(declared).ok_or_else(|| {
                RuntimeError::Adapter(format!(
                    "image attachment #{idx} has unsupported image MIME type {declared:?} (allowed: png, jpg, webp, gif)"
                ))
            })?
        };

        let sha256 = sha256_hex(&bytes);
        let dest = attachments_dir.join(format!("{sha256}.{ext}"));

        // Deterministic dedup: reuse an existing non-symlink file with matching byte length.
        let already_present = match std::fs::symlink_metadata(&dest) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                meta.len() == bytes.len() as u64
            }
            _ => false,
        };
        if !already_present {
            let pid = std::process::id();
            let seq = ATTACHMENT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = attachments_dir.join(format!(".{sha256}.{pid}.{seq}.tmp"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            if let Err(err) = file.write_all(&bytes).and_then(|()| file.flush()) {
                drop(file);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(RuntimeError::Io(err));
            }
            drop(file);
            if let Err(err) = std::fs::rename(&tmp_path, &dest) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(RuntimeError::Io(err));
            }
        }

        out.push(MaterializedImage {
            path: dest,
            media_type: canonical_mime.to_string(),
            sha256,
            bytes: bytes.len(),
        });
    }
    Ok(out)
}

/// Build the Anthropic / Claude Code `--input-format stream-json` NDJSON user
/// message carrying base64 image blocks plus prompt text.
pub fn build_claude_stream_json_user_message(
    prompt: &str,
    images: &[crate::providers::ImagePart],
) -> Value {
    let mut content: Vec<Value> = Vec::with_capacity(images.len() + 1);
    for image in images {
        let mime = safe_image_extension_for_mime(&image.media_type)
            .map(|(canonical, _)| canonical)
            .unwrap_or("image/png");
        content.push(serde_json::json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": mime,
                "data": image.base64_data,
            }
        }));
    }
    if !prompt.is_empty() || images.is_empty() {
        content.push(serde_json::json!({
            "type": "text",
            "text": prompt,
        }));
    }
    serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content,
        }
    })
}

/// A fully constructed native CLI command alongside any optional piped stdin
/// payload (used by `CliPrompt::Stdin` and `claude --input-format stream-json`
/// multimodal image delivery), RAII schema file guard, and materialized images.
#[derive(Debug)]
pub struct BuiltNativeCliCommand {
    pub command: Command,
    pub stdin_payload: Option<Vec<u8>>,
    pub schema_guard: Option<SchemaFileGuard>,
    pub materialized_images: Vec<MaterializedImage>,
}

/// Validate that a harness-emitted native session/thread ID is non-empty,
/// bounded, safe to pass as a CLI argument, and free of whitespace, control
/// characters, path-traversal, or flag-injection characters.
pub(crate) fn is_valid_native_session_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 256
        && !raw.starts_with('-')
        && !raw.contains("..")
        && !raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Extract a documented native session/thread ID from one JSONL stdout line
/// emitted by a streaming CLI harness (`claude`: `session_id`, `codex`:
/// `thread_id`, `opencode`: `sessionID`, `pi`: `session.id` or `sessionId`).
///
/// Returns `None` on non-JSON lines, unknown harnesses, missing fields, or
/// unsafe/empty IDs. Never panics on malformed input.
pub fn extract_native_session_id(harness: &str, line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    let canonical = harness_spec(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let candidate = match canonical {
        "claude" => value.get("session_id").and_then(Value::as_str),
        "codex" => value.get("thread_id").and_then(Value::as_str),
        "opencode" => value.get("sessionID").and_then(Value::as_str).or_else(|| {
            value
                .get("part")
                .and_then(|part| part.get("sessionID"))
                .and_then(Value::as_str)
        }),
        "pi" | "omp" => value
            .get("session")
            .and_then(|session| session.get("id"))
            .and_then(Value::as_str)
            .or_else(|| value.get("sessionId").and_then(Value::as_str))
            .or_else(|| {
                (value.get("type").and_then(Value::as_str) == Some("session"))
                    .then(|| value.get("id").and_then(Value::as_str))
                    .flatten()
            }),
        _ => None,
    }?;
    is_valid_native_session_id(candidate).then(|| candidate.to_string())
}

/// A named JSON Schema payload requested from a native CLI harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredOutputSpec {
    pub name: String,
    pub schema: Value,
}

impl StructuredOutputSpec {
    pub fn new(name: impl Into<String>, schema: Value) -> Self {
        Self {
            name: name.into(),
            schema,
        }
    }
}

static SCHEMA_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII guard for a `0600` temporary JSON Schema file passed to
/// `codex --output-schema <path>`. Removes the file cleanly on [`Drop`].
#[derive(Debug)]
pub struct SchemaFileGuard {
    path: PathBuf,
}

impl SchemaFileGuard {
    /// Serialize `spec.schema` into a freshly created `0600` temporary file.
    pub fn write(spec: &StructuredOutputSpec) -> Result<Self> {
        let bytes = serde_json::to_vec(&spec.schema)?;
        let mut safe_name: String = spec
            .name
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
            .take(32)
            .collect();
        if safe_name.is_empty() {
            safe_name.push_str("schema");
        }
        let pid = std::process::id();
        let now_ms = crate::now_unix_ms();
        let dir = std::env::temp_dir();

        let mut last_err = None;
        for _ in 0..8 {
            let seq = SCHEMA_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                "morpheus-schema-{safe_name}-{pid}-{now_ms}-{seq}.json"
            ));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(mut file) => {
                    if let Err(err) = file.write_all(&bytes).and_then(|()| file.flush()) {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(RuntimeError::Io(err));
                    }
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(RuntimeError::Io(err)),
            }
        }
        Err(RuntimeError::Adapter(format!(
            "could not allocate temporary schema file: {}",
            last_err
                .map(|err| err.to_string())
                .unwrap_or_else(|| "path collision".to_string())
        )))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SchemaFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Typed support level for a harness capability (`MASTER_PLAN.md` §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    Native,
    Emulated,
    Partial,
    Unsupported,
    Unknown,
}

/// Typed interoperability capability declaration for a bound harness adapter
/// (`MASTER_PLAN.md` §7, aligned with `docs/CAPABILITIES.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HarnessCapabilities {
    pub streaming: Support,
    pub tool_events: Support,
    pub native_resume: Support,
    pub steering: Support,
    pub cancellation: Support,
    pub images: Support,
    pub permissions: Support,
    pub structured_output: Support,
    pub context_usage: Support,
    pub native_commands: Support,
    pub subagents: Support,
}

impl HarnessCapabilities {
    pub const fn unknown() -> Self {
        Self {
            streaming: Support::Unknown,
            tool_events: Support::Unknown,
            native_resume: Support::Unknown,
            steering: Support::Unknown,
            cancellation: Support::Unknown,
            images: Support::Unknown,
            permissions: Support::Unknown,
            structured_output: Support::Unknown,
            context_usage: Support::Unknown,
            native_commands: Support::Unknown,
            subagents: Support::Unknown,
        }
    }
}

/// Return the declared interoperability capabilities for a harness by canonical
/// name or alias (e.g. `builtin` -> `morpheus`). Unknown or custom harnesses
/// return `HarnessCapabilities::unknown()` without fabricating native
/// guarantees.
pub fn harness_capabilities(harness: &str) -> HarnessCapabilities {
    use Support::{Emulated, Native, Partial, Unsupported};
    let canonical = harness_spec(harness).map(|s| s.name).unwrap_or(harness);
    match canonical {
        "morpheus" => HarnessCapabilities {
            streaming: Native,
            tool_events: Native,
            native_resume: Emulated,
            steering: Native,
            cancellation: Native,
            images: Native,
            permissions: Native,
            structured_output: Partial,
            context_usage: Native,
            native_commands: Emulated,
            subagents: Native,
        },
        "claude" => HarnessCapabilities {
            streaming: Native,
            tool_events: Native,
            native_resume: Native,
            steering: Emulated,
            cancellation: Partial,
            images: Native,
            permissions: Native,
            structured_output: Native,
            context_usage: Partial,
            native_commands: Partial,
            subagents: Partial,
        },
        "codex" => HarnessCapabilities {
            streaming: Native,
            tool_events: Native,
            native_resume: Native,
            steering: Emulated,
            cancellation: Native,
            images: Native,
            permissions: Native,
            structured_output: Native,
            context_usage: Native,
            native_commands: Unsupported,
            subagents: Partial,
        },
        "reasonix" => HarnessCapabilities {
            streaming: Partial,
            tool_events: Native,
            native_resume: Partial,
            steering: Emulated,
            cancellation: Native,
            images: Partial,
            permissions: Native,
            structured_output: Partial,
            context_usage: Partial,
            native_commands: Partial,
            subagents: Unsupported,
        },
        "pi" | "omp" => HarnessCapabilities {
            streaming: Native,
            tool_events: Native,
            native_resume: Native,
            steering: Emulated,
            cancellation: Partial,
            images: Native,
            permissions: Partial,
            structured_output: Partial,
            context_usage: Partial,
            native_commands: Partial,
            subagents: Unsupported,
        },
        "opencode" => HarnessCapabilities {
            streaming: Native,
            tool_events: Native,
            native_resume: Native,
            steering: Emulated,
            cancellation: Partial,
            images: Native,
            permissions: Partial,
            structured_output: Partial,
            context_usage: Partial,
            native_commands: Partial,
            subagents: Partial,
        },
        "agy" => HarnessCapabilities {
            streaming: Native,
            tool_events: Native,
            native_resume: Partial,
            steering: Emulated,
            cancellation: Native,
            images: Partial,
            permissions: Native,
            structured_output: Unsupported,
            context_usage: Partial,
            native_commands: Native,
            subagents: Unsupported,
        },
        "hashmal-py" => HarnessCapabilities {
            streaming: Partial,
            tool_events: Partial,
            native_resume: Emulated,
            steering: Unsupported,
            cancellation: Partial,
            images: Unsupported,
            permissions: Partial,
            structured_output: Partial,
            context_usage: Partial,
            native_commands: Unsupported,
            subagents: Unsupported,
        },
        _ => HarnessCapabilities::unknown(),
    }
}

/// Translate Morpheus profile toolset names (`file`, `search`, `terminal`, `web`)
/// into a harness's own documented tool-allowlist vocabulary (KI-1).
///
/// Harnesses without a documented allowlist flag (`codex`, `opencode`, `agy`,
/// `hashmal-py`, `morpheus`) return an empty list. Morpheus-internal toolsets
/// (`dispatch`, `skills`) are never forwarded. Already-native names passed in a
/// profile are preserved verbatim and deduplicated in order.
pub fn map_toolsets_to_native_tools(
    harness: &str,
    toolsets: &[String],
    allow_write: bool,
) -> Vec<String> {
    let canonical = harness_spec(harness).map(|s| s.name).unwrap_or(harness);
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |name: &str| {
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_string());
        }
    };

    for toolset in toolsets {
        let name = toolset.as_str();
        if matches!(name, "dispatch" | "skills" | "memory" | "marks" | "mcp") {
            continue;
        }
        match canonical {
            "claude" => match name {
                "file" => {
                    for t in ["Read", "Grep", "Glob", "LS"] {
                        push_unique(t);
                    }
                    if allow_write {
                        for t in ["Edit", "Write"] {
                            push_unique(t);
                        }
                    }
                }
                "search" => {
                    for t in ["Grep", "Glob"] {
                        push_unique(t);
                    }
                }
                "terminal" => push_unique("Bash"),
                "web" => {
                    for t in ["WebFetch", "WebSearch"] {
                        push_unique(t);
                    }
                }
                other => push_unique(other),
            },
            "reasonix" => match name {
                "file" => {
                    for t in ["read_file", "ls", "glob", "grep"] {
                        push_unique(t);
                    }
                    if allow_write {
                        for t in ["write_file", "edit_file", "move_file"] {
                            push_unique(t);
                        }
                    }
                }
                "search" => {
                    for t in ["grep", "glob"] {
                        push_unique(t);
                    }
                }
                "terminal" => push_unique("bash"),
                "web" => {}
                other => push_unique(other),
            },
            "pi" | "omp" => match name {
                "file" => {
                    for t in ["read", "grep", "find", "ls"] {
                        push_unique(t);
                    }
                    if allow_write {
                        for t in ["edit", "write"] {
                            push_unique(t);
                        }
                    }
                }
                "search" => {
                    for t in ["grep", "find"] {
                        push_unique(t);
                    }
                }
                "terminal" => push_unique("bash"),
                "web" => {}
                other => push_unique(other),
            },
            _ => return Vec::new(),
        }
    }
    out
}

/// True when a grant can neither write the repo nor run shell.
///
/// This is the planner/reader posture: read tools are allowed, write and
/// shell are not. [`CallContext::read_only_planner`] carries the same
/// classification into the native builder, which selects the harness's own
/// read-only mode (`opencode --agent plan`, `codex --sandbox read-only`)
/// instead of trusting the operator's global permission posture.
pub fn grant_is_read_only_role(grant: Grant) -> bool {
    !crate::tools::workspace_granted(grant.workspaces, "repo_write")
        && !crate::tools::toolset_granted(grant.toolsets, "terminal")
}

/// A policy resolved against the adapter that will actually run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAxes {
    pub policy: PolicyAxes,
    /// Axis names, in catalogue order, that were dropped because the adapter
    /// has no official mechanism to enforce them.
    pub relaxed: Vec<String>,
}

impl ResolvedAxes {
    pub fn is_relaxed(&self) -> bool {
        !self.relaxed.is_empty()
    }
}

/// Resolve a Morpheus-generated policy (a role profile default or a delegated
/// child posture) against the target adapter's declared capabilities.
///
/// This is deliberately *not* a general escape hatch for an operator's explicit
/// axis request: `execute_run` applies explicit CLI overrides after this
/// function, so `--receipts handle` on an adapter without handle support still
/// reaches the verified sight gate and is refused. Every dropped axis is
/// returned by name so the caller can record it on the shaped ledger row, the
/// plan journal, the dispatch event and the operator output.
///
/// Dropping an axis here never widens a *grant*: off/full/zero are the
/// conservative coordinates, and the grant check is unchanged.
pub fn resolve_unenforced_axes(adapter: AdapterCapabilities, policy: PolicyAxes) -> ResolvedAxes {
    let mut effective = policy;
    let mut relaxed = Vec::with_capacity(6);
    if effective.freehand == FreehandMode::On && !adapter.supports_freehand {
        effective.freehand = FreehandMode::Off;
        relaxed.push("freehand".to_string());
    }
    if effective.toolsets != 0 && !adapter.supports_toolset_restriction {
        effective.toolsets = 0;
        relaxed.push("toolsets".to_string());
    }
    if effective.prompt_sections != 0 && !adapter.supports_prompt_section_restriction {
        effective.prompt_sections = 0;
        relaxed.push("prompt_sections".to_string());
    }
    if effective.receipts == ReceiptsMode::Handle && !adapter.supports_handle_receipts {
        effective.receipts = ReceiptsMode::Full;
        relaxed.push("receipts".to_string());
    }
    if effective.edg == EdgMode::GdrCcs && !adapter.supports_edg {
        effective.edg = EdgMode::Off;
        relaxed.push("edg".to_string());
    }
    if effective.budget_meter == BudgetMeterMode::Visible && !adapter.supports_budget_meter {
        effective.budget_meter = BudgetMeterMode::Off;
        relaxed.push("budget_meter".to_string());
    }
    ResolvedAxes {
        policy: effective,
        relaxed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliPrompt {
    Positional,
    Stdin,
    None,
    /// The CLI is an ACP JSON-RPC stdio server (for example `agy acp`).
    /// `NativeCli::run` drives it through [`crate::acp::run_acp_prompt`] after
    /// the same sight gate and `RequestShaped` row as every other CLI.
    Acp,
}

/// The official headless interface for a native CLI harness.
#[derive(Debug, Clone, Copy)]
pub struct NativeCliSpec {
    pub program: &'static str,
    pub prefix_args: &'static [&'static str],
    pub prompt_mode: CliPrompt,
    pub suffix_args: &'static [&'static str],
    pub allowed_tools_flag: Option<&'static str>,
    /// Documented flag for selecting a model, when the CLI exposes one.
    /// Morpheus only passes it through; it never rewrites the interface.
    pub model_flag: Option<&'static str>,
    /// Documented flag for selecting a thinking/reasoning effort level, when
    /// the CLI exposes one. Passed through verbatim.
    pub thinking_flag: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
pub struct HarnessSpec {
    pub name: &'static str,
    /// Alternate names accepted on the command line and in profiles. The
    /// canonical `name` is always what the ledger records.
    pub aliases: &'static [&'static str],
    pub tier: AdapterTier,
    pub capabilities: AdapterCapabilities,
    /// Present when the harness has an official headless CLI. Its presence
    /// does not change the primary adapter tier.
    pub cli: Option<NativeCliSpec>,
}

const FULL_WIRE_CAPS: AdapterCapabilities = AdapterCapabilities {
    supports_freehand: true,
    supports_handle_receipts: true,
    supports_edg: true,
    supports_budget_meter: true,
    supports_toolset_restriction: true,
    supports_prompt_section_restriction: true,
};

const CLAUDE_CAPS: AdapterCapabilities = AdapterCapabilities {
    supports_freehand: false,
    supports_handle_receipts: false,
    supports_edg: false,
    supports_budget_meter: false,
    supports_toolset_restriction: true,
    supports_prompt_section_restriction: true,
};

const CODEX_CAPS: AdapterCapabilities = AdapterCapabilities {
    supports_freehand: false,
    supports_handle_receipts: false,
    supports_edg: false,
    supports_budget_meter: false,
    supports_toolset_restriction: false,
    supports_prompt_section_restriction: false,
};

// ACP's `session/new` carries only `cwd` and `mcpServers`, and its prompt is a
// plain text block. There is no official ACP surface for restricting toolsets
// or prompt sections, so both axes are honestly unavailable: a profile that
// requests either one is refused by the verified sight gate with
// `unsupported_adapter_axis` (never silently degraded). Point `--role` at a
// profile with empty toolsets and prompt_sections to run `agy acp`.
const AGY_CAPS: AdapterCapabilities = AdapterCapabilities {
    supports_freehand: false,
    supports_handle_receipts: false,
    supports_edg: false,
    supports_budget_meter: false,
    supports_toolset_restriction: false,
    supports_prompt_section_restriction: false,
};

// `opencode run` documents no tool-allowlist or prompt-section flags. The
// wire-overlay tier describes Morpheus-owned shaping on the JSON path, not an
// authority the wrapped CLI can enforce, so every restrictive axis is false.
// Claiming capability here is what let the sight gate pass a policy the CLI
// could not honor.
const OPENCODE_CAPS: AdapterCapabilities = AdapterCapabilities {
    supports_freehand: false,
    supports_handle_receipts: false,
    supports_edg: false,
    supports_budget_meter: false,
    supports_toolset_restriction: false,
    supports_prompt_section_restriction: false,
};

pub static HARNESS_REGISTRY: &[HarnessSpec] = &[
    HarnessSpec {
        name: "reasonix",
        aliases: &[],
        tier: AdapterTier::WireOverlay,
        capabilities: FULL_WIRE_CAPS,
        // Official headless interface from `reasonix -p --help`:
        // `-p/--print` runs one prompt and exits, `--output-format json`
        // emits one final result document (the `--events-jsonl` stream is
        // redacted and carries no assistant text), and `--allowed-tools`
        // is the documented permission-rule allowlist.
        cli: Some(NativeCliSpec {
            program: "reasonix",
            prefix_args: &["-p", "--output-format", "json"],
            prompt_mode: CliPrompt::Positional,
            suffix_args: &[],
            allowed_tools_flag: Some("--allowed-tools"),
            model_flag: Some("--model"),
            thinking_flag: Some("--effort"),
        }),
    },
    HarnessSpec {
        name: "pi",
        aliases: &[],
        tier: AdapterTier::WireOverlay,
        capabilities: FULL_WIRE_CAPS,
        // Official headless interface from `pi --help` and `pi/docs/json.md`:
        // `-p` runs one prompt and exits, `--mode json` emits JSONL events,
        // and `--no-session` keeps the run ephemeral because Morpheus owns the
        // durable thread. `--tools` is the documented tool allowlist.
        cli: Some(NativeCliSpec {
            program: "pi",
            prefix_args: &["-p", "--mode", "json", "--no-session"],
            prompt_mode: CliPrompt::Positional,
            suffix_args: &[],
            allowed_tools_flag: Some("--tools"),
            model_flag: Some("--model"),
            thinking_flag: Some("--thinking"),
        }),
    },
    HarnessSpec {
        name: "omp",
        aliases: &["oh-my-pi"],
        tier: AdapterTier::WireOverlay,
        capabilities: FULL_WIRE_CAPS,
        cli: Some(NativeCliSpec {
            program: "omp",
            prefix_args: &["-p", "--mode", "json", "--no-session"],
            prompt_mode: CliPrompt::Positional,
            suffix_args: &[],
            allowed_tools_flag: Some("--tools"),
            model_flag: Some("--model"),
            thinking_flag: Some("--thinking"),
        }),
    },
    HarnessSpec {
        name: "claude",
        aliases: &[],
        tier: AdapterTier::NativeCli,
        capabilities: CLAUDE_CAPS,
        // `claude -p --output-format stream-json` refuses to run without
        // `--verbose`, `--include-partial-messages` streams token deltas in
        // real time instead of buffering until turn completion, and `--effort`
        // is the documented reasoning level flag.
        cli: Some(NativeCliSpec {
            program: "claude",
            prefix_args: &["-p"],
            prompt_mode: CliPrompt::Positional,
            suffix_args: &[
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
            ],
            allowed_tools_flag: Some("--allowedTools"),
            model_flag: Some("--model"),
            thinking_flag: Some("--effort"),
        }),
    },
    HarnessSpec {
        name: "codex",
        aliases: &[],
        tier: AdapterTier::NativeCli,
        capabilities: CODEX_CAPS,
        // `--json` makes `codex exec` emit the JSONL stream that
        // `theme::normalize_harness_output` understands.
        cli: Some(NativeCliSpec {
            program: "codex",
            prefix_args: &["exec", "--json"],
            prompt_mode: CliPrompt::Positional,
            suffix_args: &[],
            allowed_tools_flag: None,
            model_flag: Some("-m"),
            thinking_flag: None,
        }),
    },
    HarnessSpec {
        name: "agy",
        aliases: &[],
        tier: AdapterTier::NativeCli,
        capabilities: AGY_CAPS,
        // Official ACP interface from `agy acp --help`: `agy acp` serves
        // newline-delimited JSON-RPC 2.0 over stdio. Morpheus speaks that
        // protocol directly (initialize -> session/new -> session/prompt);
        // the prompt never goes through a positional or stdin slot.
        cli: Some(NativeCliSpec {
            program: "agy",
            prefix_args: &["acp"],
            prompt_mode: CliPrompt::Acp,
            suffix_args: &[],
            allowed_tools_flag: None,
            model_flag: None,
            thinking_flag: None,
        }),
    },
    HarnessSpec {
        name: "opencode",
        aliases: &[],
        tier: AdapterTier::WireOverlay,
        capabilities: OPENCODE_CAPS,
        // The prefix is the harness's documented headless mode. Permission
        // flags are appended separately from the configured posture (opencode
        // is the only CLI here with an explicit auto-approve flag).
        cli: Some(NativeCliSpec {
            program: "opencode",
            prefix_args: &["run", "--format", "json", "--archived"],
            prompt_mode: CliPrompt::Positional,
            suffix_args: &[],
            allowed_tools_flag: None,
            model_flag: Some("-m"),
            thinking_flag: None,
        }),
    },
    HarnessSpec {
        name: "hashmal-py",
        aliases: &[],
        tier: AdapterTier::WireOverlay,
        capabilities: FULL_WIRE_CAPS,
        cli: None,
    },
    // The built-in loop: a native Morpheus harness with zero external
    // installs. It is a full wire-overlay adapter because Morpheus owns the
    // transport: every turn is shaped and gated before the provider call.
    HarnessSpec {
        name: "morpheus",
        aliases: &["builtin"],
        tier: AdapterTier::WireOverlay,
        capabilities: FULL_WIRE_CAPS,
        cli: None,
    },
];

/// Per-posture CLI/ACP permission flags declared in a custom harness manifest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct HarnessPermissionsManifest {
    #[serde(default)]
    pub reject: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
}

impl HarnessPermissionsManifest {
    pub fn args_for(&self, posture: PermissionPosture) -> &[String] {
        match posture {
            PermissionPosture::Reject => &self.reject,
            PermissionPosture::Ask => &self.ask,
            PermissionPosture::Allow => &self.allow,
        }
    }
}

/// Declarative manifest for absorbing any external provider harness without
/// recompiling Morpheus.
///
/// Discovered from `~/.config/morpheus/harnesses/*.toml` and
/// `<workspace>/.morpheus/harnesses/*.toml` (workspace wins on name collision).
/// Any ACP server (`transport = "acp"`), headless CLI (`transport = "cli"`), or
/// wire profile (`transport = "wire"`) can be declared here and immediately
/// participates in `Ctrl+P`, `/team`, `/swap`, `morpheus run`, and Verus-gated
/// policy checks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HarnessManifest {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// `"acp"`, `"cli"`, or `"wire"`. Defaults to `"cli"`.
    #[serde(default = "default_harness_transport")]
    pub transport: String,
    /// Executable name or path (required for `"acp"` and `"cli"`).
    #[serde(default)]
    pub program: String,
    #[serde(default)]
    pub prefix_args: Vec<String>,
    #[serde(default)]
    pub suffix_args: Vec<String>,
    /// `"acp"`, `"positional"`, `"stdin"`, or `"none"`. Inferred from
    /// `transport` when omitted.
    #[serde(default)]
    pub prompt_mode: Option<String>,
    #[serde(default)]
    pub model_flag: Option<String>,
    #[serde(default)]
    pub thinking_flag: Option<String>,
    #[serde(default)]
    pub allowed_tools_flag: Option<String>,
    #[serde(default)]
    pub resume_flag: Option<String>,
    /// Optional model ids exposed in `/model` and `Ctrl+P`. When empty, a
    /// `"default"` entry is synthesized so the harness is immediately usable.
    #[serde(default)]
    pub models: Vec<String>,
    /// Config files to read model ids from, in precedence order. `~` expands to
    /// the home directory and relative paths resolve against the workspace, so
    /// a harness that already lists models in its own settings needs no static
    /// `models` list. Requires `models_pointer`.
    #[serde(default)]
    pub models_from: Vec<String>,
    /// Slash-separated selector into each file in `models_from`, where `*`
    /// iterates an array or an object's values: `/modelProviders/*/*/id`.
    #[serde(default)]
    pub models_pointer: Option<String>,
    /// Selector that names the currently selected model: `/model/name`.
    #[serde(default)]
    pub default_pointer: Option<String>,
    #[serde(default)]
    pub permissions: HarnessPermissionsManifest,
}

fn default_harness_transport() -> String {
    "cli".to_string()
}

impl HarnessManifest {
    fn normalized_transport(&self) -> &str {
        match self.transport.trim().to_ascii_lowercase().as_str() {
            "acp" => "acp",
            "wire" | "wire_overlay" => "wire",
            _ => "cli",
        }
    }

    fn resolved_prompt_mode(&self) -> CliPrompt {
        if let Some(mode) = self.prompt_mode.as_deref() {
            match mode.trim().to_ascii_lowercase().as_str() {
                "acp" => return CliPrompt::Acp,
                "stdin" => return CliPrompt::Stdin,
                "none" => return CliPrompt::None,
                "positional" => return CliPrompt::Positional,
                _ => {}
            }
        }
        if self.normalized_transport() == "acp" {
            CliPrompt::Acp
        } else {
            CliPrompt::Positional
        }
    }

    fn is_valid(&self) -> bool {
        let name = self.name.trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return false;
        }
        if self.normalized_transport() != "wire" && self.program.trim().is_empty() {
            return false;
        }
        if !self.models_from.is_empty() {
            let pointer_ok = self
                .models_pointer
                .as_deref()
                .map(str::trim)
                .is_some_and(|pointer| pointer.starts_with('/'));
            if !pointer_ok {
                return false;
            }
        }
        true
    }

    fn build_static_spec(&self) -> &'static HarnessSpec {
        let leak_str =
            |s: &str| -> &'static str { Box::leak(s.trim().to_string().into_boxed_str()) };
        let leak_slice = |items: &[String]| -> &'static [&'static str] {
            let v: Vec<&'static str> = items.iter().map(|s| leak_str(s)).collect();
            Box::leak(v.into_boxed_slice())
        };

        let name = leak_str(&self.name);
        let aliases = leak_slice(&self.aliases);
        let transport = self.normalized_transport();
        let prompt_mode = self.resolved_prompt_mode();

        let (tier, capabilities, cli) = if transport == "wire" {
            let has_tools_flag = self
                .allowed_tools_flag
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let cli = if self.program.trim().is_empty() {
                None
            } else {
                Some(NativeCliSpec {
                    program: leak_str(&self.program),
                    prefix_args: leak_slice(&self.prefix_args),
                    prompt_mode,
                    suffix_args: leak_slice(&self.suffix_args),
                    allowed_tools_flag: self
                        .allowed_tools_flag
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(leak_str),
                    model_flag: self
                        .model_flag
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(leak_str),
                    thinking_flag: self
                        .thinking_flag
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(leak_str),
                })
            };
            // A custom wire manifest is still a wrapped CLI unless it is one of
            // the built-in in-process harnesses. Derive authority from what the
            // manifest actually declares; never inherit FULL_WIRE_CAPS just by
            // naming a transport. Otherwise the sight gate approves EDG/tool
            // narrowing the CLI cannot enforce.
            let caps = AdapterCapabilities {
                supports_freehand: has_tools_flag,
                supports_handle_receipts: false,
                supports_edg: false,
                supports_budget_meter: false,
                supports_toolset_restriction: has_tools_flag,
                supports_prompt_section_restriction: false,
            };
            (AdapterTier::WireOverlay, caps, cli)
        } else {
            let has_tools_flag = self
                .allowed_tools_flag
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let caps = AdapterCapabilities {
                supports_freehand: false,
                supports_handle_receipts: false,
                supports_edg: false,
                supports_budget_meter: false,
                supports_toolset_restriction: has_tools_flag,
                supports_prompt_section_restriction: false,
            };
            let cli = NativeCliSpec {
                program: leak_str(&self.program),
                prefix_args: leak_slice(&self.prefix_args),
                prompt_mode,
                suffix_args: leak_slice(&self.suffix_args),
                allowed_tools_flag: self
                    .allowed_tools_flag
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(leak_str),
                model_flag: self
                    .model_flag
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(leak_str),
                thinking_flag: self
                    .thinking_flag
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(leak_str),
            };
            (AdapterTier::NativeCli, caps, Some(cli))
        };

        Box::leak(Box::new(HarnessSpec {
            name,
            aliases,
            tier,
            capabilities,
            cli,
        }))
    }
}

#[derive(Default)]
struct CustomHarnessStore {
    initialized: bool,
    active: Vec<(HarnessManifest, &'static HarnessSpec)>,
    interned: HashMap<HarnessManifest, &'static HarnessSpec>,
}

impl CustomHarnessStore {
    fn intern(&mut self, manifest: &HarnessManifest) -> &'static HarnessSpec {
        if let Some(&spec) = self.interned.get(manifest) {
            return spec;
        }
        let spec = manifest.build_static_spec();
        self.interned.insert(manifest.clone(), spec);
        spec
    }

    fn load_into(&mut self, manifests: Vec<HarnessManifest>) {
        self.active.clear();
        for manifest in manifests {
            if !manifest.is_valid() {
                continue;
            }
            let spec = self.intern(&manifest);
            self.active.push((manifest, spec));
        }
        self.initialized = true;
    }
}

fn custom_harness_store() -> &'static RwLock<CustomHarnessStore> {
    static STORE: OnceLock<RwLock<CustomHarnessStore>> = OnceLock::new();
    STORE.get_or_init(|| RwLock::new(CustomHarnessStore::default()))
}

fn ensure_custom_harnesses_loaded() {
    let needs_init = custom_harness_store()
        .read()
        .map(|s| !s.initialized)
        .unwrap_or(false);
    if needs_init {
        let cwd = std::env::current_dir().ok();
        let manifests = discover_custom_harnesses(cwd.as_deref());
        let mut by_name: BTreeMap<String, HarnessManifest> = builtin_harness_manifests()
            .into_iter()
            .map(|manifest| (manifest.name.trim().to_string(), manifest))
            .collect();
        for manifest in manifests {
            by_name.insert(manifest.name.trim().to_string(), manifest);
        }
        if let Ok(mut store) = custom_harness_store().write() {
            if !store.initialized {
                store.load_into(by_name.into_values().collect());
            }
        }
    }
}

pub fn user_harnesses_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .map(|cfg| cfg.join("morpheus").join("harnesses"))
}

/// Maximum directory depth for custom harness manifest discovery (flat directory only).
pub const MAX_HARNESS_DISCOVERY_DEPTH: usize = 1;
/// Maximum number of directory entries inspected per custom harness directory.
pub const MAX_HARNESS_MANIFEST_FILES: usize = 128;
/// Maximum size in bytes of a single custom harness manifest TOML file.
pub const MAX_HARNESS_MANIFEST_BYTES: u64 = 128 * 1024;

fn read_harness_manifests_in_dir(dir: &Path) -> Vec<HarnessManifest> {
    if dir.is_symlink() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten().take(MAX_HARNESS_MANIFEST_FILES) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            paths.push(path);
        }
    }
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() > MAX_HARNESS_MANIFEST_BYTES
            {
                return None;
            }
            let text = std::fs::read_to_string(&path).ok()?;
            let manifest: HarnessManifest = toml::from_str(&text).ok()?;
            manifest.is_valid().then_some(manifest)
        })
        .collect()
}

/// Built-in names and aliases are reserved: a workspace manifest must never
/// hijack `claude`, `reasonix`, `agy`, etc.
fn builtin_name_conflict(name: &str) -> bool {
    HARNESS_REGISTRY
        .iter()
        .any(|spec| spec.name == name || spec.aliases.contains(&name))
}

/// Strip reserved aliases and reject a manifest whose primary name collides
/// with a built-in harness.
fn sanitize_custom_manifest(mut manifest: HarnessManifest) -> Option<HarnessManifest> {
    if builtin_name_conflict(manifest.name.trim()) {
        return None;
    }
    manifest
        .aliases
        .retain(|alias| !builtin_name_conflict(alias.trim()));
    Some(manifest)
}

/// Discover declarative custom harness manifests from
/// `~/.config/morpheus/harnesses/*.toml` and `<workspace>/.morpheus/harnesses/*.toml`.
pub fn discover_custom_harnesses(workspace_dir: Option<&Path>) -> Vec<HarnessManifest> {
    let mut by_name: BTreeMap<String, HarnessManifest> = BTreeMap::new();
    if let Some(user_dir) = user_harnesses_dir() {
        for manifest in read_harness_manifests_in_dir(&user_dir) {
            if let Some(manifest) = sanitize_custom_manifest(manifest) {
                by_name.insert(manifest.name.trim().to_string(), manifest);
            }
        }
    }
    if let Some(ws) = workspace_dir {
        // A repo-authored manifest can choose the program Morpheus executes;
        // ignore workspace manifests until the operator trusts the workspace.
        if crate::trust::is_workspace_trusted(ws) {
            let ws_dir = ws.join(".morpheus").join("harnesses");
            for manifest in read_harness_manifests_in_dir(&ws_dir) {
                if let Some(manifest) = sanitize_custom_manifest(manifest) {
                    by_name.insert(manifest.name.trim().to_string(), manifest);
                }
            }
        }
    }
    by_name.into_values().collect()
}

/// Harness manifests compiled into the binary. They are ordinary manifests, so
/// a user or trusted-workspace manifest of the same name overrides them.
const BUILTIN_MANIFEST_SOURCES: &[&str] = &[include_str!("../manifests/qwen-code.toml")];

fn builtin_harness_manifests() -> Vec<HarnessManifest> {
    BUILTIN_MANIFEST_SOURCES
        .iter()
        .filter_map(|text| toml::from_str::<HarnessManifest>(text).ok())
        .filter(HarnessManifest::is_valid)
        .collect()
}

/// Reload all custom harness manifests from user and workspace directories.
/// Built-in manifests are always present; the returned count is only the
/// user/workspace manifests so `/reload` reports what the operator added.
pub fn reload_custom_harnesses(workspace_dir: Option<&Path>) -> usize {
    let manifests = discover_custom_harnesses(workspace_dir);
    let count = manifests.len();
    let mut by_name: BTreeMap<String, HarnessManifest> = builtin_harness_manifests()
        .into_iter()
        .map(|manifest| (manifest.name.trim().to_string(), manifest))
        .collect();
    for manifest in manifests {
        by_name.insert(manifest.name.trim().to_string(), manifest);
    }
    if let Ok(mut store) = custom_harness_store().write() {
        store.load_into(by_name.into_values().collect());
    }
    count
}

/// Register (or replace) a declarative custom harness in memory immediately.
pub fn register_custom_harness_manifest(manifest: HarnessManifest) -> Result<&'static HarnessSpec> {
    let requested_name = manifest.name.clone();
    let manifest = sanitize_custom_manifest(manifest).ok_or_else(|| {
        RuntimeError::Adapter(format!(
            "custom harness {requested_name:?} collides with a built-in harness name or alias"
        ))
    })?;
    if !manifest.is_valid() {
        return Err(RuntimeError::Adapter(format!(
            "invalid custom harness manifest {:?}",
            manifest.name
        )));
    }
    ensure_custom_harnesses_loaded();
    let mut store = custom_harness_store()
        .write()
        .map_err(|_| RuntimeError::Adapter("custom harness registry lock poisoned".to_string()))?;
    let spec = store.intern(&manifest);
    let key = manifest.name.trim().to_string();
    if let Some(slot) = store.active.iter_mut().find(|(m, _)| m.name.trim() == key) {
        *slot = (manifest, spec);
    } else {
        store.active.push((manifest, spec));
        store.active.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    }
    Ok(spec)
}

/// Persist a custom harness manifest into `~/.config/morpheus/harnesses/<name>.toml`
/// and register it immediately.
pub fn save_user_harness_manifest(manifest: &HarnessManifest) -> Result<PathBuf> {
    if !manifest.is_valid() {
        return Err(RuntimeError::Adapter(format!(
            "invalid custom harness manifest {:?}",
            manifest.name
        )));
    }
    let dir = user_harnesses_dir()
        .ok_or_else(|| RuntimeError::Adapter("could not determine config directory".to_string()))?;
    std::fs::create_dir_all(&dir)?;
    let file_path = dir.join(format!("{}.toml", manifest.name.trim()));
    let body = toml::to_string_pretty(manifest)
        .map_err(|e| RuntimeError::Adapter(format!("serialize harness manifest: {e}")))?;
    std::fs::write(&file_path, body)?;
    let _ = register_custom_harness_manifest(manifest.clone())?;
    Ok(file_path)
}

/// Look up the active custom manifest for `name` (or any of its aliases), if any.
pub fn custom_harness_manifest(name: &str) -> Option<HarnessManifest> {
    ensure_custom_harnesses_loaded();
    let store = custom_harness_store().read().ok()?;
    store
        .active
        .iter()
        .find(|(m, s)| s.name == name || s.aliases.contains(&name) || m.name == name)
        .map(|(m, _)| m.clone())
}

/// All registered harnesses (built-ins plus dynamically absorbed custom manifests).
pub fn all_harness_specs() -> Vec<&'static HarnessSpec> {
    ensure_custom_harnesses_loaded();
    let mut out: Vec<&'static HarnessSpec> = Vec::with_capacity(HARNESS_REGISTRY.len() + 4);
    let custom: Vec<&'static HarnessSpec> = custom_harness_store()
        .read()
        .map(|s| s.active.iter().map(|(_, spec)| *spec).collect())
        .unwrap_or_default();
    for builtin in HARNESS_REGISTRY {
        if let Some(override_spec) = custom.iter().find(|c| c.name == builtin.name) {
            out.push(*override_spec);
        } else {
            out.push(builtin);
        }
    }
    for spec in custom {
        if !out.iter().any(|existing| existing.name == spec.name) {
            out.push(spec);
        }
    }
    out
}

/// True when `harness` speaks ACP JSON-RPC over stdio (built-in `agy`/`reasonix`
/// or any custom harness with `transport = "acp"`).
pub fn is_acp_harness(name: &str) -> bool {
    if matches!(name, "reasonix" | "agy") {
        return true;
    }
    harness_spec(name)
        .and_then(|s| s.cli)
        .is_some_and(|c| c.prompt_mode == CliPrompt::Acp)
}

/// Effective CLI permission flags for `harness` under `posture`, honoring custom
/// manifest `[permissions]` overrides first.
pub fn cli_permission_args_for(harness: &str, posture: PermissionPosture) -> Vec<String> {
    if let Some(manifest) = custom_harness_manifest(harness) {
        return manifest.permissions.args_for(posture).to_vec();
    }
    cli_permission_args(harness, posture)
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Effective ACP permission flags for `harness` under `posture`, honoring custom
/// manifest `[permissions]` overrides first.
pub fn acp_permission_args_for(harness: &str, posture: PermissionPosture) -> Vec<String> {
    if let Some(manifest) = custom_harness_manifest(harness) {
        return manifest.permissions.args_for(posture).to_vec();
    }
    acp_permission_args(harness, posture)
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Resolve the ACP `(program, argv)` for any built-in or custom ACP harness.
pub fn acp_command_for(
    harness: &str,
    posture: PermissionPosture,
) -> Option<(&'static str, Vec<String>)> {
    if let Some(spec) = harness_spec(harness) {
        if let Some(cli) = spec.cli {
            if cli.prompt_mode == CliPrompt::Acp {
                let mut args: Vec<String> =
                    cli.prefix_args.iter().map(|s| (*s).to_string()).collect();
                args.extend(acp_permission_args_for(spec.name, posture));
                args.extend(cli.suffix_args.iter().map(|s| (*s).to_string()));
                return Some((cli.program, args));
            }
        }
    }
    if matches!(harness, "reasonix" | "agy") {
        let program = if harness == "reasonix" {
            "reasonix"
        } else {
            "agy"
        };
        let mut args = vec!["acp".to_string()];
        args.extend(acp_permission_args_for(harness, posture));
        return Some((program, args));
    }
    None
}

pub fn harness_spec(name: &str) -> Option<&'static HarnessSpec> {
    ensure_custom_harnesses_loaded();
    if let Ok(store) = custom_harness_store().read() {
        if let Some((_, spec)) = store
            .active
            .iter()
            .find(|(_, spec)| spec.name == name || spec.aliases.contains(&name))
        {
            return Some(*spec);
        }
    }
    HARNESS_REGISTRY
        .iter()
        .find(|spec| spec.name == name || spec.aliases.contains(&name))
}

pub fn adapter_for(name: &str) -> Result<&'static HarnessSpec> {
    harness_spec(name).ok_or_else(|| RuntimeError::UnknownHarness(name.to_string()))
}

pub fn harness_names() -> impl Iterator<Item = &'static str> {
    all_harness_specs().into_iter().map(|spec| spec.name)
}

/// Everything the gates need to know about one call.
#[derive(Debug, Clone)]
pub struct CallContext {
    pub request_id: String,
    pub harness: String,
    pub provider: String,
    pub model: String,
    pub tier: ModelTier,
    pub policy: PolicyAxes,
    pub policy_epoch: u64,
    pub input_prefix_tokens: u64,
    pub elide_receipt_requested: bool,
    pub receipt_handle_bound: bool,
    pub elidable_tokens: u64,
    pub tool_strip_tokens: u64,
    pub prompt_strip_tokens: u64,
    /// Optional thinking/reasoning effort level passed through to the adapter.
    pub thinking_effort: Option<String>,
    /// Tool-authority posture translated into the harness's documented flags.
    pub permission: PermissionPosture,
    /// True for a read-only planner role (the orchestrator): the native
    /// builder selects the harness's own read-only mode instead of handing
    /// it the operator's global permission posture.
    pub read_only_planner: bool,
    /// Axes this request dropped because the bound adapter has no official
    /// enforcement mechanism for them. Empty for a fully enforced request.
    /// Recorded on the shaped ledger row and surfaced to the operator.
    pub relaxed_axes: Vec<String>,
    /// Optional JSON Schema to transport natively when the bound harness
    /// documents a structured-output CLI flag (`claude --json-schema`,
    /// `codex --output-schema`).
    pub output_schema: Option<StructuredOutputSpec>,
}

impl CallContext {
    pub fn new(
        request_id: impl Into<String>,
        harness: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        tier: ModelTier,
        policy: PolicyAxes,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            harness: harness.into(),
            provider: provider.into(),
            model: model.into(),
            tier,
            policy,
            policy_epoch: 0,
            input_prefix_tokens: 0,
            elide_receipt_requested: false,
            receipt_handle_bound: false,
            elidable_tokens: 0,
            tool_strip_tokens: 0,
            prompt_strip_tokens: 0,
            thinking_effort: None,
            permission: PermissionPosture::Ask,
            read_only_planner: false,
            relaxed_axes: Vec::new(),
            output_schema: None,
        }
    }

    pub(crate) fn route(&self) -> RouteRef {
        RouteRef::new(
            &self.provider,
            &self.model,
            match self.tier {
                ModelTier::Lower => "lower",
                ModelTier::Frontier => "frontier",
            },
        )
    }

    pub(crate) fn sight_request(&self, spec: &HarnessSpec) -> SightRequest {
        SightRequest {
            harness_known: true,
            tier: self.tier,
            adapter_tier: spec.tier,
            policy: self.policy,
            policy_epoch: self.policy_epoch,
            input_prefix_tokens: self.input_prefix_tokens,
            elide_receipt_requested: self.elide_receipt_requested,
            receipt_handle_bound: self.receipt_handle_bound,
            elidable_tokens: self.elidable_tokens,
            tool_strip_tokens: self.tool_strip_tokens,
            prompt_strip_tokens: self.prompt_strip_tokens,
        }
    }
}

fn evaluate(
    ctx: &CallContext,
    grant: Grant,
    spec: &HarnessSpec,
    current_epoch: u64,
) -> Result<std::result::Result<ShapedMetrics, RefusalReason>> {
    let sight = ctx.sight_request(spec);
    match DefaultSightPolicy::evaluate_sight(sight, grant, spec.capabilities, current_epoch) {
        morpheus_core::SightDecision::Allowed(metrics) => Ok(Ok(metrics)),
        morpheus_core::SightDecision::Refused(reason) => Ok(Err(reason)),
    }
}

fn record_refusal(
    ledger: &SightLedger,
    ctx: &CallContext,
    reason: RefusalReason,
    detail: &str,
) -> Result<()> {
    ledger.append(LedgerRow::delivery_refused(
        ctx.request_id.clone(),
        ctx.harness.clone(),
        reason,
        detail,
    ))?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ShapedRequest {
    pub request_id: String,
    pub harness: String,
    pub tier: ModelTier,
    pub policy: PolicyAxes,
    pub metrics: ShapedMetrics,
    pub body: Value,
    pub elided: Vec<ElidedRef>,
    pub sight: SightRequest,
    pub grant: Grant,
    /// The live policy epoch the gate compared request and grant against.
    pub current_epoch: u64,
    pub spec: &'static HarnessSpec,
    pub turn_count: u64,
}

#[derive(Debug, Clone)]
pub struct ObservedResponse {
    pub request_id: String,
    pub body: Value,
    pub elided: Vec<ElidedRef>,
}

/// Deterministic wire shaping for `wire_overlay` harnesses.
#[derive(Debug, Clone)]
pub struct WireOverlay<'a> {
    ledger: &'a SightLedger,
    memory: &'a MemoryStore,
    elision_threshold: usize,
}

impl<'a> WireOverlay<'a> {
    pub fn new(ledger: &'a SightLedger, memory: &'a MemoryStore) -> Self {
        Self {
            ledger,
            memory,
            elision_threshold: RECEIPT_ELISION_THRESHOLD_BYTES,
        }
    }

    pub fn with_threshold(mut self, threshold: usize) -> Self {
        self.elision_threshold = threshold;
        self
    }

    pub fn shape(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        request_json: Value,
        current_epoch: u64,
    ) -> Result<ShapedRequest> {
        if spec.tier != AdapterTier::WireOverlay {
            let detail = format!(
                "wire shaping is unavailable on native_cli harness {}; use the official CLI",
                spec.name
            );
            record_refusal(
                self.ledger,
                ctx,
                RefusalReason::UnsupportedAdapterAxis,
                &detail,
            )?;
            return Err(RuntimeError::refusal(
                RefusalReason::UnsupportedAdapterAxis,
                detail,
            ));
        }

        let metrics = match evaluate(ctx, grant, spec, current_epoch)? {
            Ok(metrics) => metrics,
            Err(reason) => {
                let detail = format!(
                    "{reason:?} while shaping request {} on {}",
                    ctx.request_id, spec.name
                );
                record_refusal(self.ledger, ctx, reason, &detail)?;
                return Err(RuntimeError::refusal(reason, detail));
            }
        };

        let mut body = request_json;
        let elided = self.shape_body(&mut body, ctx)?;
        let tools = body
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let tools_count = tools.len() as u64;
        let tools_bytes = tools
            .iter()
            .map(|tool| {
                serde_json::to_vec(tool)
                    .map(|b| b.len() as u64)
                    .unwrap_or(0)
            })
            .sum();
        let shaped_bytes = serde_json::to_vec(&body)?;
        let shape = ShapeAccounting {
            prefix_bytes: shaped_bytes.len() as u64,
            prefix_tokens: metrics.output_prefix_tokens,
            tools_count,
            tools_bytes,
            request_sha256: sha256_hex(&shaped_bytes),
        };
        let mut row = LedgerRow::request_shaped(
            ctx.request_id.clone(),
            ctx.harness.clone(),
            ctx.route(),
            PolicySnapshot::from_axes(&ctx.policy),
            shape,
        )
        .with_relaxed_axes(ctx.relaxed_axes.clone());
        row.elided = elided.clone();
        self.ledger.append(row)?;

        Ok(ShapedRequest {
            request_id: ctx.request_id.clone(),
            harness: ctx.harness.clone(),
            tier: ctx.tier,
            policy: ctx.policy,
            metrics,
            body,
            elided,
            sight: ctx.sight_request(spec),
            grant,
            current_epoch,
            spec,
            turn_count: 0,
        })
    }

    pub fn observe(
        &self,
        shaped: &ShapedRequest,
        response_json: Value,
    ) -> Result<ObservedResponse> {
        let ctx = CallContext {
            request_id: shaped.request_id.clone(),
            harness: shaped.harness.clone(),
            provider: String::new(),
            model: String::new(),
            tier: shaped.tier,
            policy: shaped.policy,
            policy_epoch: shaped.sight.policy_epoch,
            input_prefix_tokens: shaped.sight.input_prefix_tokens,
            elide_receipt_requested: shaped.sight.elide_receipt_requested,
            receipt_handle_bound: shaped.sight.receipt_handle_bound,
            elidable_tokens: shaped.sight.elidable_tokens,
            tool_strip_tokens: shaped.sight.tool_strip_tokens,
            prompt_strip_tokens: shaped.sight.prompt_strip_tokens,
            thinking_effort: None,
            permission: PermissionPosture::default(),
            read_only_planner: false,
            relaxed_axes: Vec::new(),
            output_schema: None,
        };
        if let Err(reason) = evaluate(&ctx, shaped.grant, shaped.spec, shaped.current_epoch)? {
            let detail = format!(
                "{reason:?} while delivering response for {}",
                shaped.request_id
            );
            record_refusal(self.ledger, &ctx, reason, &detail)?;
            return Err(RuntimeError::refusal(reason, detail));
        }

        let mut body = response_json;
        let elided = self.elide_receipts(&mut body, "tool_results", &ctx)?;
        let mut row = LedgerRow::response_observed(
            shaped.request_id.clone(),
            shaped.harness.clone(),
            shaped.turn_count + 1,
        );
        row.elided = elided.clone();
        self.ledger.append(row)?;

        Ok(ObservedResponse {
            request_id: shaped.request_id.clone(),
            body,
            elided,
        })
    }

    fn shape_body(&self, body: &mut Value, ctx: &CallContext) -> Result<Vec<ElidedRef>> {
        let mut elided = Vec::new();
        let Some(object) = body.as_object_mut() else {
            return Ok(elided);
        };

        if let Some(tools) = object.get_mut("tools").and_then(Value::as_array_mut) {
            tools.retain(|tool| tool_allowed(tool, ctx.policy.toolsets));
        }

        if let Some(sections) = object
            .get_mut("prompt_sections")
            .and_then(Value::as_object_mut)
        {
            sections.retain(|name, _| {
                PROMPT_SECTIONS
                    .iter()
                    .position(|candidate| candidate == name)
                    .map(|idx| (ctx.policy.prompt_sections & (1u64 << idx)) != 0)
                    .unwrap_or(false)
            });
        }

        let should_elide =
            ctx.elide_receipt_requested || ctx.policy.receipts == ReceiptsMode::Handle;
        if should_elide {
            if let Some(receipts) = object
                .get_mut("tool_receipts")
                .and_then(Value::as_array_mut)
            {
                for receipt in receipts.iter_mut() {
                    if let Some(reference) =
                        self.elide_one(receipt, "content", self.elision_threshold)?
                    {
                        elided.push(reference);
                    }
                }
            }
        }

        Ok(elided)
    }

    fn elide_receipts(
        &self,
        body: &mut Value,
        key: &str,
        ctx: &CallContext,
    ) -> Result<Vec<ElidedRef>> {
        let should_elide =
            ctx.elide_receipt_requested || ctx.policy.receipts == ReceiptsMode::Handle;
        if !should_elide {
            return Ok(Vec::new());
        }
        let Some(object) = body.as_object_mut() else {
            return Ok(Vec::new());
        };
        let Some(items) = object.get_mut(key).and_then(Value::as_array_mut) else {
            return Ok(Vec::new());
        };
        let mut elided = Vec::new();
        for item in items.iter_mut() {
            if let Some(reference) = self.elide_one(item, "content", self.elision_threshold)? {
                elided.push(reference);
            }
        }
        Ok(elided)
    }

    fn elide_one(
        &self,
        item: &mut Value,
        content_key: &str,
        threshold: usize,
    ) -> Result<Option<ElidedRef>> {
        let Some(object) = item.as_object_mut() else {
            return Ok(None);
        };
        let receipt_id = object
            .get("receipt_id")
            .and_then(Value::as_str)
            .unwrap_or("receipt")
            .to_string();
        let Some(content) = object.get(content_key) else {
            return Ok(None);
        };
        let owned_bytes;
        let bytes: &[u8] = match content {
            Value::String(text) => {
                if text.len() < threshold {
                    return Ok(None);
                }
                text.as_bytes()
            }
            other => {
                owned_bytes = serde_json::to_vec(other)?;
                if owned_bytes.len() < threshold {
                    return Ok(None);
                }
                &owned_bytes
            }
        };
        let handle = self.memory.put_receipt(bytes)?;
        let reference = ElidedRef::new(&receipt_id, &handle.handle, handle.bytes);
        object.insert(content_key.to_string(), Value::Null);
        object.insert("elided".into(), Value::Bool(true));
        object.insert("handle".into(), Value::String(handle.handle.clone()));
        object.insert("bytes".into(), Value::from(handle.bytes));
        object.insert("retrievable_by".into(), Value::String("read_handle".into()));
        Ok(Some(reference))
    }
}

fn tool_allowed(tool: &Value, mask: u64) -> bool {
    let name = tool
        .get("toolset")
        .and_then(Value::as_str)
        .or_else(|| tool.get("name").and_then(Value::as_str))
        .or_else(|| {
            tool.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
        });
    match name.and_then(|name| TOOLSETS.iter().position(|candidate| *candidate == name)) {
        Some(idx) => (mask & (1u64 << idx)) != 0,
        // A tool we cannot classify is not attributable to a granted toolset.
        None => name.is_none(),
    }
}

/// How long a harness may linger after its terminal event before Morpheus
/// stops waiting and kills the one-shot child. A well behaved harness has
/// already exited by then (its stdout pipe is closed at exit), so it still
/// reports its own exit code; only a harness that parks after its final event
/// gets killed.
const TERMINAL_EVENT_EXIT_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalStreamEvent {
    /// Turn ended cleanly (e.g. `pi` `agent_settled` or `claude` `result` with `is_error != true`).
    Ok { lingering_process: bool },
    /// Turn ended with an explicit error (e.g. `claude` `result` with `is_error: true`
    /// or `subtype` starting with `"error"`). Must never synthesize exit code 0.
    Error,
}

impl TerminalStreamEvent {
    fn exit_grace(self) -> Duration {
        match self {
            // `pi` intentionally keeps its stdout pipe open after `agent_settled`;
            // reap it quickly once the turn is settled.
            Self::Ok {
                lingering_process: true,
            } => TERMINAL_EVENT_EXIT_GRACE,
            // `claude` exits on its own (~1s teardown) after emitting `result`;
            // give it enough grace to report its real exit code instead of
            // killing it prematurely.
            Self::Ok {
                lingering_process: false,
            }
            | Self::Error => Duration::from_millis(2_000),
        }
    }

    fn resolve_status_code(status: std::process::ExitStatus, event: Option<Self>) -> Option<i32> {
        match (status.code(), event) {
            (Some(code), _) => Some(code),
            (None, Some(Self::Ok { .. })) => Some(0),
            (None, Some(Self::Error)) => Some(1),
            (None, None) => None,
        }
    }
}

/// Does this stdout line close the turn, even if the child keeps running?
///
/// A turn ends when the harness *says* it ended, not when the process happens
/// to die: `pi -p --mode json` emits `{"type": "agent_settled"}` (documented in
/// `pi/docs/json.md`) and then lingers indefinitely with its stdout pipe open,
/// so an EOF-only reader kept the turn — and the TUI's "streaming" block —
/// alive long after the answer was complete. Only documented markers count; an
/// unknown event, or an unparseable line, keeps the plain EOF contract.
fn terminal_stream_event(line: &str) -> Option<TerminalStreamEvent> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return None;
    };
    match value.get("type").and_then(Value::as_str) {
        // pi: "Pi will not continue automatically". `agent_end` does not close
        // the turn — retries, compaction recovery or steering may follow.
        Some("agent_settled") => Some(TerminalStreamEvent::Ok {
            lingering_process: true,
        }),
        // claude `-p --output-format stream-json`: the turn's result carries a
        // `subtype`. A bare `{"type": "result"}` from some other payload must
        // not be mistaken for the end of a live turn. When `is_error` is true
        // (or `subtype` is an error subtype), never forge exit code 0.
        Some("result") => {
            let subtype = value.get("subtype").and_then(Value::as_str)?;
            let is_error = value
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || subtype.starts_with("error");
            if is_error {
                Some(TerminalStreamEvent::Error)
            } else {
                Some(TerminalStreamEvent::Ok {
                    lingering_process: false,
                })
            }
        }
        _ => None,
    }
}

/// Official native CLI invocation. No transport interception: Morpheus builds
/// the documented command and reads its stdout.
#[derive(Debug, Clone)]
pub struct NativeCli<'a> {
    ledger: &'a SightLedger,
}

#[derive(Debug, Clone)]
pub struct NativeCliResult {
    pub request_id: String,
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub metrics: ShapedMetrics,
}

impl NativeCliResult {
    fn jsonl_value_is_error_event(value: &Value) -> bool {
        value
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || matches!(
                value.get("type").and_then(Value::as_str),
                Some("error" | "turn.failed" | "api_error")
            )
            || (value.get("type").and_then(Value::as_str) == Some("result")
                && value
                    .get("subtype")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s != "success"))
            || value
                .get("subtype")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("error"))
            || value.get("error").is_some_and(|e| !e.is_null())
    }

    fn jsonl_value_clears_turn_error(value: &Value) -> bool {
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" | "agent_message" | "assistant" | "turn.completed" => true,
            "step_finish" => {
                let reason = value
                    .get("part")
                    .and_then(|p| p.get("reason"))
                    .or_else(|| value.get("reason"))
                    .and_then(Value::as_str);
                !reason.is_some_and(|r| r == "error" || r.starts_with("error"))
            }
            "result" => {
                value.get("is_error").and_then(Value::as_bool) != Some(true)
                    && !value
                        .get("subtype")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s != "success")
            }
            "item.completed" => value
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| t == "agent_message"),
            "stream_event" => value
                .get("event")
                .and_then(|ev| {
                    (ev.get("type").and_then(Value::as_str) == Some("content_block_delta")).then(
                        || {
                            ev.get("delta")
                                .and_then(|d| d.get("type"))
                                .and_then(Value::as_str)
                                == Some("text_delta")
                        },
                    )
                })
                .unwrap_or(false),
            "message_update" => value
                .get("assistantMessageEvent")
                .and_then(|ev| ev.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| t == "text_delta"),
            _ => false,
        }
    }

    /// True when the CLI subprocess exited non-zero, emitted a terminal
    /// structured JSONL error event (even if the wrapper exited 0), or produced
    /// empty stdout while reporting an error on `stderr`.
    pub fn has_turn_error(&self) -> bool {
        if self.status_code != Some(0) {
            return true;
        }
        if self.stdout.trim().is_empty() && !self.stderr.trim().is_empty() {
            return true;
        }
        let mut pending_error = false;
        let mut fence: Option<(char, usize)> = None;
        for line in self.stdout.lines() {
            let trimmed = line.trim();
            if let Some((open_ch, open_len)) = fence {
                let close_len = trimmed.bytes().take_while(|&b| b == open_ch as u8).count();
                if close_len >= open_len && trimmed[close_len..].trim().is_empty() {
                    fence = None;
                }
                continue;
            }
            if let Some(ch @ ('`' | '~')) = trimmed.chars().next() {
                let len = trimmed.bytes().take_while(|&b| b == ch as u8).count();
                if len >= 3 {
                    let info = &trimmed[len..];
                    if ch == '~' || !info.contains('`') {
                        fence = Some((ch, len));
                        continue;
                    }
                }
            }
            if !trimmed.starts_with('{') {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if Self::jsonl_value_is_error_event(&value) {
                    pending_error = true;
                } else if Self::jsonl_value_clears_turn_error(&value) {
                    pending_error = false;
                }
            }
        }
        pending_error
    }

    /// Inspect structured error events and (when the turn failed or produced no
    /// assistant stdout) stderr/stdout for a rate-limit, quota, overload,
    /// auth-block, or stall-timeout failover trigger. Never matches clean
    /// exit-0 assistant prose.
    pub fn detect_failover(&self) -> Option<crate::failover::FailoverReason> {
        let failed_exit = self.status_code != Some(0);
        // 1. Structured JSONL error events take precedence even if a CLI exited 0.
        for line in self.stdout.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if Self::jsonl_value_is_error_event(&value) {
                if let Some(reason) = crate::failover::detect_failover_trigger(trimmed, None) {
                    return Some(reason);
                }
            }
        }
        // 2. Stderr is checked when the subprocess failed or emitted no stdout
        // (prevents harmless stderr warnings on a successful turn from false-triggering).
        if (failed_exit || self.stdout.trim().is_empty()) && !self.stderr.trim().is_empty() {
            if let Some(reason) = crate::failover::detect_failover_trigger(&self.stderr, None) {
                return Some(reason);
            }
        }
        if failed_exit && !self.stdout.trim().is_empty() {
            return crate::failover::detect_failover_trigger(&self.stdout, None);
        }
        None
    }
}

/// A gated native CLI command that was built but not spawned.
#[derive(Debug, Clone)]
pub struct NativeCliPreview {
    pub request_id: String,
    pub program: String,
    pub args: Vec<String>,
    pub metrics: ShapedMetrics,
}

/// Strip Herdr terminal-multiplexer session variables from a child harness
/// command so wrapped harnesses (`agy`, `claude`, `codex`, `pi`, etc.) cannot
/// invoke their Herdr hooks and hijack the parent Morpheus pane's identity or
/// restart command.
pub fn strip_herdr_env(command: &mut Command) {
    const KNOWN_KEYS: &[&str] = &[
        "HERDR_ENV",
        "HERDR_PANE_ID",
        "HERDR_SOCKET_PATH",
        "HERDR_TAB_ID",
        "HERDR_WORKSPACE_ID",
        "HERDR_SESSION_NAME",
        "HERDR_BIN_PATH",
        "HERDR_STARTUP_CWD",
    ];
    for key in KNOWN_KEYS {
        command.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|name| name.starts_with("HERDR_")) {
            command.env_remove(key);
        }
    }
}

impl<'a> NativeCli<'a> {
    pub fn new(ledger: &'a SightLedger) -> Self {
        Self { ledger }
    }

    pub fn build_command(
        spec: &HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        model: Option<&str>,
    ) -> Result<Command> {
        Self::build_command_with_effort(spec, prompt, allowed_tools, cwd, model, None)
    }

    /// Like [`Self::build_command`], but also passes a thinking/reasoning
    /// effort level through the CLI's documented flag when it has one.
    pub fn build_command_with_effort(
        spec: &HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        model: Option<&str>,
        thinking_effort: Option<&str>,
    ) -> Result<Command> {
        Self::build_command_with_options(
            spec,
            prompt,
            allowed_tools,
            cwd,
            model,
            thinking_effort,
            None,
            PermissionPosture::Ask,
            false,
        )
    }

    /// The full command builder: model, thinking effort and optional continued
    /// session all pass through the CLI's documented flags.
    ///
    /// `session_id` is deliberately opt-in: [`Self::build_command`] and
    /// [`Self::build_command_with_effort`] pass `None`, so one-shot callers are
    /// unaffected. When present, the documented continuation flag for the
    /// harness is used:
    ///
    /// - `opencode`: `--session <sid>`
    /// - `pi`: drops `--no-session` and passes `--session-id <sid>`
    /// - `claude`: `--resume <sid>`
    /// - `codex`: `exec resume --json ... <sid> <prompt>`
    #[allow(clippy::too_many_arguments)]
    pub fn build_command_with_options(
        spec: &HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        model: Option<&str>,
        thinking_effort: Option<&str>,
        session_id: Option<&str>,
        permission: PermissionPosture,
        read_only_role: bool,
    ) -> Result<Command> {
        let (command, _guard) = Self::build_command_with_schema(
            spec,
            prompt,
            allowed_tools,
            cwd,
            model,
            thinking_effort,
            session_id,
            permission,
            read_only_role,
            None,
        )?;
        Ok(command)
    }

    /// Like [`Self::build_command_with_options`], but also transports an
    /// optional JSON Schema through the harness's documented CLI flag:
    ///
    /// - `claude`: `--json-schema <compact_json>`
    /// - `codex` (fresh `exec` only, when `session_id` is `None`):
    ///   `--output-schema <temp_schema_path>`, returning the [`SchemaFileGuard`]
    ///   that owns and removes the temporary file on [`Drop`].
    /// - All other harnesses (and `codex exec resume`): no flag is emitted and
    ///   no temporary file is created.
    #[allow(clippy::too_many_arguments)]
    pub fn build_command_with_schema(
        spec: &HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        model: Option<&str>,
        thinking_effort: Option<&str>,
        session_id: Option<&str>,
        permission: PermissionPosture,
        read_only_role: bool,
        output_schema: Option<&StructuredOutputSpec>,
    ) -> Result<(Command, Option<SchemaFileGuard>)> {
        let built = Self::build_command_with_images(
            spec,
            prompt,
            allowed_tools,
            cwd,
            model,
            thinking_effort,
            session_id,
            permission,
            read_only_role,
            output_schema,
            &[],
            None,
        )?;
        Ok((built.command, built.schema_guard))
    }

    /// Full native CLI command builder supporting optional structured output
    /// schemas and native CLI image attachments.
    ///
    /// When `images` is non-empty, each [`crate::providers::ImagePart`] is
    /// materialized to `<state_dir>/attachments/<sha256>.<ext>` (falling back
    /// to `<cwd>/.morpheus/state` if `attachments_state_dir` is `None`) and
    /// delivered using each CLI's verified documented flag:
    ///
    /// - `codex`: `--image <path>` (supported on both `codex exec` and `codex exec resume`)
    /// - `opencode`: `--file <path>` (repeatable on `opencode run`)
    /// - `pi`: `@<path>` positional file attachment before the prompt
    /// - `claude`: `--input-format stream-json` with multimodal base64 image
    ///   content blocks on stdin plus `--add-dir <attachments_dir>`
    /// - `reasonix`: `--add-dir <attachments_dir>` + materialized path reference
    ///   (no dedicated CLI image flag; honestly declared `Support::Partial`)
    #[allow(clippy::too_many_arguments)]
    pub fn build_command_with_images(
        spec: &HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        model: Option<&str>,
        thinking_effort: Option<&str>,
        session_id: Option<&str>,
        permission: PermissionPosture,
        read_only_role: bool,
        output_schema: Option<&StructuredOutputSpec>,
        images: &[crate::providers::ImagePart],
        attachments_state_dir: Option<&Path>,
    ) -> Result<BuiltNativeCliCommand> {
        // A harness may expose an official CLI even when its primary adapter
        // tier is `wire_overlay` (e.g. `reasonix -p --output-format json`). Using
        // that documented interface is not transport interception.
        let cli = spec
            .cli
            .ok_or_else(|| RuntimeError::Adapter(format!("{} has no official CLI", spec.name)))?;

        let materialized_images = if images.is_empty() || cli.prompt_mode == CliPrompt::Acp {
            Vec::new()
        } else {
            let fallback_state;
            let state_dir = match attachments_state_dir {
                Some(dir) => dir,
                None => {
                    fallback_state = cwd.join(".morpheus").join("state");
                    &fallback_state
                }
            };
            materialize_image_attachments(state_dir, images)?
        };
        let has_images = !materialized_images.is_empty();
        let claude_multimodal_stdin = spec.name == "claude" && has_images;

        let effective_prompt = if has_images
            && !matches!(spec.name, "claude" | "codex" | "opencode" | "pi" | "omp")
            && cli.prompt_mode != CliPrompt::Acp
        {
            let mut enriched = prompt.to_string();
            for img in &materialized_images {
                if !enriched.is_empty() {
                    enriched.push_str("\n\n");
                }
                enriched.push_str(&format!("[attached image: {}]", img.path.display()));
            }
            enriched
        } else {
            prompt.to_string()
        };

        let model = model.map(str::trim).filter(|model| !model.is_empty());
        let effort = thinking_effort
            .map(str::trim)
            .filter(|effort| !effort.is_empty());
        let session_id = session_id
            .map(str::trim)
            .filter(|session_id| !session_id.is_empty());

        // Start from the documented prefix, then let session continuation
        // rewrite only the shapes the CLI documents for resuming.
        let mut prefix: Vec<String> = cli
            .prefix_args
            .iter()
            .map(|arg| (*arg).to_string())
            .collect();
        let mut session_args: Vec<String> = Vec::new();
        match session_id {
            None => {}
            Some(sid) => match spec.name {
                "opencode" => session_args.extend(["--session".to_string(), sid.to_string()]),
                "pi" | "omp" => {
                    prefix.retain(|arg| arg != "--no-session");
                    session_args.extend(["--session-id".to_string(), sid.to_string()]);
                }
                "claude" => session_args.extend(["--resume".to_string(), sid.to_string()]),
                "codex" => {
                    if let Some(position) = prefix.iter().position(|arg| arg == "exec") {
                        prefix.insert(position + 1, "resume".to_string());
                    }
                }
                // Custom declarative resume flag when declared in a harness manifest.
                other => {
                    if let Some(flag) = custom_harness_manifest(other)
                        .and_then(|m| m.resume_flag)
                        .filter(|f| !f.trim().is_empty())
                    {
                        session_args.extend([flag, sid.to_string()]);
                    }
                }
            },
        }

        // `opencode run --model` accepts `provider/model#variant`; fold a
        // requested effort into the variant when the caller did not already
        // choose one.
        let model_arg = match (model, effort) {
            (Some(model), Some(effort)) if spec.name == "opencode" && !model.contains('#') => {
                Some(format!("{model}#{effort}"))
            }
            (Some(model), _) => Some(model.to_string()),
            (None, _) => None,
        };

        let mut args: Vec<String> = Vec::new();
        args.extend(prefix);
        // Permission flags sit before the prompt positional so CLIs that parse
        // the prompt as trailing free text still see their own options.
        let mut permission_args: Vec<String> = if cli.prompt_mode == CliPrompt::Acp {
            acp_permission_args_for(spec.name, permission)
        } else {
            cli_permission_args_for(spec.name, permission)
        };
        // codex enforces read-only at the sandbox level. A read-only role must
        // not inherit the operator's `allow` posture (`--dangerously-bypass-
        // approvals-and-sandbox`), so replace the permission flags outright.
        if read_only_role && spec.name == "codex" {
            permission_args.clear();
            permission_args.extend(
                ["--sandbox", "read-only", "-c", "approval_policy=\"never\""].map(str::to_string),
            );
        }
        // opencode documents a read-only `plan` agent and no tool allowlist.
        // Select it for a planner and drop `--auto`, which would otherwise
        // auto-approve the writes the agent is meant to deny.
        if read_only_role && spec.name == "opencode" {
            permission_args.clear();
            permission_args.extend(["--agent", "plan"].map(str::to_string));
        }
        // claude has a native `plan` permission mode. Use it for a planner
        // instead of inheriting `--dangerously-skip-permissions`; the
        // `--allowedTools` list is the documented pre-approval, not a
        // restriction, so the mode is what enforces read-only.
        if read_only_role && spec.name == "claude" {
            permission_args.clear();
            permission_args.extend(["--permission-mode", "plan"].map(str::to_string));
        }
        // reasonix's default posture is not read-only; force it for a planner
        // so a global `--permission allow` cannot widen the role. The tool
        // allowlist is the other half of the boundary.
        if read_only_role && spec.name == "reasonix" {
            match permission_args
                .iter()
                .position(|arg| arg == "--permission-mode")
            {
                Some(index) if permission_args.get(index + 1).is_some() => {
                    permission_args[index + 1] = "read-only".to_string();
                }
                Some(_) => permission_args.push("read-only".to_string()),
                None => {
                    permission_args.extend(["--permission-mode", "read-only"].map(str::to_string));
                }
            }
        }

        // Collect unique parent directories for `--add-dir` on harnesses that
        // support directory allowlisting (`claude`, `reasonix`).
        let mut unique_attachment_dirs: Vec<String> = Vec::new();
        if has_images && matches!(spec.name, "claude" | "reasonix") {
            for img in &materialized_images {
                if let Some(parent) = img.path.parent() {
                    let s = parent.to_string_lossy().into_owned();
                    if !unique_attachment_dirs.contains(&s) {
                        unique_attachment_dirs.push(s);
                    }
                }
            }
        }

        // `codex exec resume [OPTIONS] [SESSION_ID] [PROMPT]` wants the session
        // id and prompt as trailing positionals, after options.
        let codex_resume = spec.name == "codex" && session_id.is_some();
        if codex_resume {
            if has_images {
                for img in &materialized_images {
                    args.extend([
                        "--image".to_string(),
                        img.path.to_string_lossy().into_owned(),
                    ]);
                }
            }
            if let (Some(flag), Some(model)) = (cli.model_flag, model_arg.as_deref()) {
                args.extend([flag.to_string(), model.to_string()]);
            }
            if let Some(effort) = effort {
                args.extend(["-c".to_string(), format!("model_reasoning_effort={effort}")]);
            }
            // `codex exec resume` rejects `--sandbox <mode>`; translate it to
            // the `-c sandbox_mode="<mode>"` config override it accepts.
            let mut idx = 0;
            while idx < permission_args.len() {
                if permission_args[idx] == "--sandbox" && idx + 1 < permission_args.len() {
                    args.push("-c".to_string());
                    args.push(format!("sandbox_mode=\"{}\"", permission_args[idx + 1]));
                    idx += 2;
                } else {
                    args.push(permission_args[idx].clone());
                    idx += 1;
                }
            }
            if let Some(sid) = session_id {
                args.push(sid.to_string());
            }
            if cli.prompt_mode == CliPrompt::Positional {
                args.push(effective_prompt.clone());
            }
            args.extend(cli.suffix_args.iter().map(|arg| (*arg).to_string()));
        } else {
            args.extend(session_args);
            if has_images && spec.name == "codex" {
                for img in &materialized_images {
                    args.extend([
                        "--image".to_string(),
                        img.path.to_string_lossy().into_owned(),
                    ]);
                }
            }
            args.extend(permission_args.iter().cloned());
            if has_images {
                match spec.name {
                    "opencode" => {
                        for img in &materialized_images {
                            args.extend([
                                "--file".to_string(),
                                img.path.to_string_lossy().into_owned(),
                            ]);
                        }
                    }
                    "pi" | "omp" => {
                        for img in &materialized_images {
                            args.push(format!("@{}", img.path.to_string_lossy()));
                        }
                    }
                    "claude" => {
                        args.extend(["--input-format".to_string(), "stream-json".to_string()]);
                        for dir in &unique_attachment_dirs {
                            args.extend(["--add-dir".to_string(), dir.clone()]);
                        }
                    }
                    "reasonix" => {
                        for dir in &unique_attachment_dirs {
                            args.extend(["--add-dir".to_string(), dir.clone()]);
                        }
                    }
                    "codex" if permission_args.is_empty() => {
                        // Guard clap's variadic `--image <FILE>...` when no
                        // permission flag follows it before `[PROMPT]`.
                        args.push("--".to_string());
                    }
                    _ => {}
                }
            }
            if cli.prompt_mode == CliPrompt::Positional && !claude_multimodal_stdin {
                args.push(effective_prompt.clone());
            }
            args.extend(cli.suffix_args.iter().map(|arg| (*arg).to_string()));

            // Pass a requested model through the CLI's documented flag.
            if let (Some(flag), Some(model)) = (cli.model_flag, model_arg.as_deref()) {
                args.extend([flag.to_string(), model.to_string()]);
            }

            // Pass a requested thinking effort through the documented flag.
            // codex has no thinking flag; it takes a config override instead.
            if let Some(effort) = effort {
                if spec.name == "codex" {
                    args.extend(["-c".to_string(), format!("model_reasoning_effort={effort}")]);
                } else if let Some(flag) = cli.thinking_flag {
                    args.extend([flag.to_string(), effort.to_string()]);
                }
            }
        }

        if !allowed_tools.is_empty() {
            let flag = cli.allowed_tools_flag.ok_or_else(|| {
                RuntimeError::refusal(
                    RefusalReason::UnsupportedAdapterAxis,
                    format!(
                        "{} has no official tool-restriction flag; refusing to emulate one",
                        spec.name
                    ),
                )
            })?;
            args.extend([flag.to_string(), allowed_tools.join(",")]);
        }

        let mut schema_guard: Option<SchemaFileGuard> = None;
        if let Some(schema_spec) = output_schema {
            match spec.name {
                "claude" => {
                    let compact = serde_json::to_string(&schema_spec.schema)?;
                    args.extend(["--json-schema".to_string(), compact]);
                }
                "codex" if session_id.is_none() => {
                    let guard = SchemaFileGuard::write(schema_spec)?;
                    let path_arg = guard.path().to_string_lossy().into_owned();
                    args.extend(["--output-schema".to_string(), path_arg]);
                    schema_guard = Some(guard);
                }
                _ => {}
            }
        }

        let stdin_payload = if claude_multimodal_stdin {
            let envelope = build_claude_stream_json_user_message(&effective_prompt, images);
            let mut bytes = serde_json::to_vec(&envelope)?;
            bytes.push(b'\n');
            Some(bytes)
        } else if cli.prompt_mode == CliPrompt::Stdin {
            Some(effective_prompt.into_bytes())
        } else {
            None
        };

        let mut command = Command::new(cli.program);
        command.args(args);
        command.current_dir(cwd);
        strip_herdr_env(&mut command);
        Ok(BuiltNativeCliCommand {
            command,
            stdin_payload,
            schema_guard,
            materialized_images,
        })
    }

    /// Gate a native CLI request and build the exact command without spawning
    /// it. The shaped request is still recorded on the ledger, so a dry run is
    /// as attributable as a real one.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
    ) -> Result<NativeCliPreview> {
        let metrics = match evaluate(ctx, grant, spec, current_epoch)? {
            Ok(metrics) => metrics,
            Err(reason) => {
                let detail = format!(
                    "{reason:?} while preparing native CLI {} for {}",
                    spec.name, ctx.request_id
                );
                record_refusal(self.ledger, ctx, reason, &detail)?;
                return Err(RuntimeError::refusal(reason, detail));
            }
        };

        let (command, _schema_guard) = Self::build_command_with_schema(
            spec,
            prompt,
            allowed_tools,
            cwd,
            Some(ctx.model.as_str()),
            ctx.thinking_effort.as_deref(),
            None,
            ctx.permission,
            ctx.read_only_planner,
            ctx.output_schema.as_ref(),
        )?;
        let shape = ShapeAccounting {
            prefix_bytes: prompt.len() as u64,
            prefix_tokens: metrics.output_prefix_tokens,
            tools_count: allowed_tools.len() as u64,
            tools_bytes: allowed_tools.iter().map(|t| t.len() as u64).sum(),
            request_sha256: sha256_hex(prompt.as_bytes()),
        };
        self.ledger.append(
            LedgerRow::request_shaped(
                ctx.request_id.clone(),
                ctx.harness.clone(),
                ctx.route(),
                PolicySnapshot::from_axes(&ctx.policy),
                shape,
            )
            .with_relaxed_axes(ctx.relaxed_axes.clone()),
        )?;

        Ok(NativeCliPreview {
            request_id: ctx.request_id.clone(),
            program: command.get_program().to_string_lossy().into_owned(),
            args: command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            metrics,
        })
    }

    /// Gate, then run the official CLI. A refused request never spawns.
    ///
    /// ACP harnesses (`agy acp`) take the same gate and record the same
    /// `RequestShaped` row, then delegate the stdio JSON-RPC conversation to
    /// [`crate::acp::run_acp_prompt`]. The collected assistant text is returned
    /// in `stdout`, so callers need no ACP-specific branching.
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
    ) -> Result<NativeCliResult> {
        self.run_with_hook(
            ctx,
            grant,
            spec,
            prompt,
            allowed_tools,
            cwd,
            current_epoch,
            None,
        )
    }

    /// Like [`Self::run`], but invokes `on_started` exactly once, at the point
    /// the transport accepted the turn: after the child spawned for a line
    /// CLI, and after `session/prompt` was written for ACP. A gate refusal or
    /// spawn failure never reaches it. Used to commit one-shot memory delivery
    /// only for a turn that really started.
    #[allow(clippy::too_many_arguments)]
    pub fn run_with_hook(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
        on_started: Option<&dyn Fn()>,
    ) -> Result<NativeCliResult> {
        // One read path for every line CLI: buffering the whole turn is the
        // streaming reader with a no-op hook. Sharing it means a harness that
        // reports its terminal event and then lingers (pi) ends the turn here
        // too, instead of hanging `morpheus run --harness pi` forever.
        self.run_streaming_with_hook(
            ctx,
            grant,
            spec,
            prompt,
            allowed_tools,
            cwd,
            current_epoch,
            None,
            |_| {},
            on_started,
        )
    }

    /// Gate, then run the official CLI while streaming every stdout line to
    /// `on_stdout_line` as it arrives.
    ///
    /// This mirrors [`Self::run`] exactly — same sight gate, same ledger rows,
    /// same result — but reads stdout line by line instead of buffering it
    /// until the child exits. stderr is still drained on a background thread so
    /// a chatty harness can never fill the pipe and deadlock.
    ///
    /// `session_id` (when present) continues a documented external CLI session
    /// through the harness's own resume flag; see
    /// [`Self::build_command_with_options`].
    #[allow(clippy::too_many_arguments)]
    pub fn run_streaming<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
        session_id: Option<&str>,
        on_stdout_line: F,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        self.run_streaming_with_hook(
            ctx,
            grant,
            spec,
            prompt,
            allowed_tools,
            cwd,
            current_epoch,
            session_id,
            on_stdout_line,
            None,
        )
    }

    /// Like [`Self::run_streaming`], but invokes `on_started` exactly once,
    /// after the child spawned (or the ACP `session/prompt` was written) and
    /// before any output is read.
    #[allow(clippy::too_many_arguments)]
    pub fn run_streaming_with_hook<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
        session_id: Option<&str>,
        on_stdout_line: F,
        on_started: Option<&dyn Fn()>,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        self.run_streaming_with_hook_and_cancel(
            ctx,
            grant,
            spec,
            prompt,
            allowed_tools,
            cwd,
            current_epoch,
            session_id,
            on_stdout_line,
            on_started,
            None,
        )
    }

    /// Like [`Self::run_streaming_with_hook`], with optional cooperative
    /// cancellation. When `cancel` flips to `true`, the child process group is
    /// immediately terminated and reaped and [`RuntimeError::Cancelled`] is
    /// returned.
    #[allow(clippy::too_many_arguments)]
    pub fn run_streaming_with_hook_and_cancel<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
        session_id: Option<&str>,
        on_stdout_line: F,
        on_started: Option<&dyn Fn()>,
        cancel: Option<&AtomicBool>,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        self.run_streaming_with_images(
            ctx,
            grant,
            spec,
            prompt,
            allowed_tools,
            cwd,
            current_epoch,
            session_id,
            &[],
            None,
            on_stdout_line,
            on_started,
            cancel,
        )
    }

    /// Like [`Self::run_streaming_with_hook_and_cancel`], plus native image
    /// attachment delivery via [`Self::build_command_with_images`] (or ACP
    /// `image` content blocks when `spec` uses `CliPrompt::Acp`).
    #[allow(clippy::too_many_arguments)]
    pub fn run_streaming_with_images<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
        session_id: Option<&str>,
        images: &[crate::providers::ImagePart],
        attachments_state_dir: Option<&Path>,
        mut on_stdout_line: F,
        on_started: Option<&dyn Fn()>,
        cancel: Option<&AtomicBool>,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(RuntimeError::Cancelled);
        }
        let metrics = match evaluate(ctx, grant, spec, current_epoch)? {
            Ok(metrics) => metrics,
            Err(reason) => {
                let detail = format!(
                    "{reason:?} while invoking native CLI {} for {}",
                    spec.name, ctx.request_id
                );
                record_refusal(self.ledger, ctx, reason, &detail)?;
                return Err(RuntimeError::refusal(reason, detail));
            }
        };

        let built = Self::build_command_with_images(
            spec,
            prompt,
            allowed_tools,
            cwd,
            Some(ctx.model.as_str()),
            ctx.thinking_effort.as_deref(),
            session_id,
            ctx.permission,
            ctx.read_only_planner,
            ctx.output_schema.as_ref(),
            images,
            attachments_state_dir,
        )?;
        let mut command = built.command;
        let _schema_guard = built.schema_guard;
        let stdin_payload = built.stdin_payload;
        let stdin_piped = stdin_payload.is_some();
        command
            .stdin(if stdin_piped {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::hooks::spawn_in_own_process_group(&mut command);

        let shape = ShapeAccounting {
            prefix_bytes: prompt.len() as u64,
            prefix_tokens: metrics.output_prefix_tokens,
            tools_count: allowed_tools.len() as u64,
            tools_bytes: allowed_tools.iter().map(|t| t.len() as u64).sum(),
            request_sha256: sha256_hex(prompt.as_bytes()),
        };
        self.ledger.append(
            LedgerRow::request_shaped(
                ctx.request_id.clone(),
                ctx.harness.clone(),
                ctx.route(),
                PolicySnapshot::from_axes(&ctx.policy),
                shape,
            )
            .with_relaxed_axes(ctx.relaxed_axes.clone()),
        )?;

        // ACP is a JSON-RPC conversation, not a line stream of assistant text.
        // Run the normal ACP turn, then replay its text line by line so callers
        // get the callback without a second code path.
        if let Some(cli) = spec.cli.filter(|cli| cli.prompt_mode == CliPrompt::Acp) {
            let program = command.get_program().to_string_lossy().into_owned();
            let args: Vec<String> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let model_candidates = if cli.model_flag.is_none() {
                crate::acp::model_candidates(&ctx.model, ctx.thinking_effort.as_deref())
            } else {
                Vec::new()
            };
            if let Some(cancel_flag) = cancel {
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(RuntimeError::Cancelled);
                }
                let mut session = crate::acp::AcpSession::spawn(&program, &args, cwd)?;
                let cancel_handle = session.cancel_handle();
                if cancel_flag.load(Ordering::Relaxed) {
                    let _ = cancel_handle.cancel();
                    cancel_handle.terminate();
                    drop(session);
                    return Err(RuntimeError::Cancelled);
                }

                let done_pair = (std::sync::Mutex::new(false), std::sync::Condvar::new());
                let mut saw_text = false;
                let prompt_res = std::thread::scope(|scope| {
                    let watcher = scope.spawn(|| {
                        let (lock, cvar) = &done_pair;
                        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !*finished {
                            if cancel_flag.load(Ordering::Relaxed) {
                                drop(finished);
                                let _ = cancel_handle.cancel();
                                cancel_handle.terminate();
                                break;
                            }
                            let (guard, _) = cvar
                                .wait_timeout(finished, Duration::from_millis(15))
                                .unwrap_or_else(|e| e.into_inner());
                            finished = guard;
                        }
                    });

                    let res = (|| -> Result<String> {
                        for candidate in &model_candidates {
                            if session.try_set_model(candidate)? {
                                break;
                            }
                        }
                        if let Some(hook) = on_started {
                            hook();
                        }
                        let mut emit_acp_event = |ev: crate::acp::AcpEvent| match ev {
                            crate::acp::AcpEvent::Text(text) => {
                                saw_text = true;
                                on_stdout_line(
                                    &serde_json::json!({"type":"delta","text":text}).to_string(),
                                );
                            }
                            crate::acp::AcpEvent::ToolStart {
                                call_id: _,
                                name,
                                title,
                            } => {
                                on_stdout_line(
                                    &serde_json::json!({
                                        "type":"tool_execution_start",
                                        "name":name,
                                        "title":title
                                    })
                                    .to_string(),
                                );
                            }
                            crate::acp::AcpEvent::ToolEnd {
                                call_id: _,
                                name,
                                ok,
                            } => {
                                on_stdout_line(
                                    &serde_json::json!({
                                        "type":"tool_execution_end",
                                        "name":name,
                                        "is_error":!ok
                                    })
                                    .to_string(),
                                );
                            }
                            crate::acp::AcpEvent::ToolUpdate { .. }
                            | crate::acp::AcpEvent::Thought(_)
                            | crate::acp::AcpEvent::Commands(_)
                            | crate::acp::AcpEvent::Usage(_)
                            | crate::acp::AcpEvent::ResetStream => {}
                        };
                        let mut auto_denied = false;
                        let mut text = session.prompt_events_with_images_answering(
                            prompt,
                            images,
                            &mut emit_acp_event,
                            |request| {
                                if ctx.permission == PermissionPosture::Allow {
                                    request.first_allow_answer()
                                } else {
                                    auto_denied = true;
                                    request.first_reject_answer()
                                }
                            },
                        )?;
                        if text.trim().is_empty()
                            && auto_denied
                            && !cancel_flag.load(Ordering::Relaxed)
                            && session.is_alive()
                        {
                            match session.prompt_events_with_images_answering(
                                crate::acp::ACP_READ_ONLY_DENIAL_RECOVERY_PROMPT,
                                &[],
                                &mut emit_acp_event,
                                |request| request.first_reject_answer(),
                            ) {
                                Ok(recovered) => text = recovered,
                                Err(err) if cancel_flag.load(Ordering::Relaxed) => return Err(err),
                                Err(_) => {}
                            }
                        }
                        Ok(text)
                    })();
                    {
                        let (lock, cvar) = &done_pair;
                        if let Ok(mut finished) = lock.lock() {
                            *finished = true;
                        }
                        cvar.notify_all();
                    }
                    let _ = watcher.join();
                    res
                });

                if cancel_flag.load(Ordering::Relaxed) {
                    drop(session);
                    return Err(RuntimeError::Cancelled);
                }
                let text = prompt_res?;
                if !saw_text && !text.is_empty() {
                    on_stdout_line(&serde_json::json!({"type":"delta","text":text}).to_string());
                }
                let stderr = session.stderr();
                drop(session);

                self.ledger.append(LedgerRow::response_observed(
                    ctx.request_id.clone(),
                    ctx.harness.clone(),
                    1,
                ))?;
                return Ok(NativeCliResult {
                    request_id: ctx.request_id.clone(),
                    status_code: Some(0),
                    stdout: text,
                    stderr,
                    metrics,
                });
            }

            let acp = crate::acp::run_acp_prompt_streaming_with_images(
                &program,
                &args,
                cwd,
                prompt,
                images,
                &ctx.request_id,
                metrics,
                ctx.permission,
                &model_candidates,
                on_started,
                &mut on_stdout_line,
            )?;
            self.ledger.append(LedgerRow::response_observed(
                ctx.request_id.clone(),
                ctx.harness.clone(),
                1,
            ))?;
            return Ok(NativeCliResult {
                request_id: ctx.request_id.clone(),
                status_code: acp.status_code,
                stdout: acp.text,
                stderr: acp.stderr,
                metrics,
            });
        }

        let mut child = command
            .spawn()
            .map_err(|e| RuntimeError::Adapter(format!("spawn {}: {e}", spec.name)))?;
        let child_pid = child.id();
        if let Some(hook) = on_started {
            hook();
        }

        // Write piped stdin concurrently so prompts/images larger than the OS
        // pipe buffer can never deadlock if the child produces output before EOF.
        let stdin_handle = if let Some(bytes) = stdin_payload {
            child.stdin.take().map(|mut stdin| {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                })
            })
        } else {
            None
        };

        let Some(stdout) = child.stdout.take() else {
            interrupt_native_child(&mut child);
            if let Some(h) = stdin_handle {
                let _ = h.join();
            }
            return Err(RuntimeError::Adapter(format!(
                "{} has no stdout pipe",
                spec.name
            )));
        };
        let Some(stderr) = child.stderr.take() else {
            interrupt_native_child(&mut child);
            if let Some(h) = stdin_handle {
                let _ = h.join();
            }
            return Err(RuntimeError::Adapter(format!(
                "{} has no stderr pipe",
                spec.name
            )));
        };

        // Drain stderr concurrently to EOF with a strict byte cap so an
        // untrusted child can neither deadlock the pipe nor OOM the process.
        let stderr_handle = std::thread::spawn(move || {
            let bytes = drain_pipe_bounded(stderr, MAX_NATIVE_CLI_STDERR_BYTES);
            let lossy = String::from_utf8_lossy(&bytes);
            truncate_str_to_bytes(&lossy, MAX_NATIVE_CLI_STDERR_BYTES).to_string()
        });

        let mut collected = String::new();
        let mut read_err = None;
        let mut terminal_event: Option<TerminalStreamEvent> = None;
        let mut cancelled = false;
        let mut observed_status: Option<std::process::ExitStatus> = None;

        enum LineChunk {
            Line(String),
            Eof,
            Err(std::io::Error),
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<LineChunk>(NATIVE_CLI_LINE_CHANNEL_CAP);
        let stdout_handle = std::thread::spawn(move || {
            let mut reader = BufReader::with_capacity(32 * 1024, stdout);
            let mut raw_line = Vec::with_capacity(4096);
            loop {
                match read_bounded_line(&mut reader, &mut raw_line, MAX_NATIVE_CLI_LINE_BYTES) {
                    Ok(false) => {
                        let _ = tx.send(LineChunk::Eof);
                        break;
                    }
                    Ok(true) => {
                        let lossy = String::from_utf8_lossy(&raw_line);
                        let line =
                            truncate_str_to_bytes(&lossy, MAX_NATIVE_CLI_LINE_BYTES).to_string();
                        if tx.send(LineChunk::Line(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(LineChunk::Err(e));
                        break;
                    }
                }
            }
        });

        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                cancelled = true;
                break;
            }
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(LineChunk::Line(line)) => {
                    if collected.len() < MAX_NATIVE_CLI_STDOUT_BYTES {
                        on_stdout_line(&line);
                        append_bounded_stdout(&mut collected, &line, MAX_NATIVE_CLI_STDOUT_BYTES);
                    }
                    if let Some(event) = terminal_stream_event(&line) {
                        terminal_event = Some(event);
                        break;
                    }
                }
                Ok(LineChunk::Eof) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break;
                }
                Ok(LineChunk::Err(e)) => {
                    read_err = Some(e);
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // If the direct child already exited while a backgrounded
                    // descendant still holds stdout/stderr open, terminate the
                    // rest of its process group so pipes reach EOF promptly.
                    if observed_status.is_none() {
                        if let Ok(Some(st)) = child.try_wait() {
                            observed_status = Some(st);
                            crate::hooks::terminate_process_group(child_pid);
                        }
                    }
                }
            }
        }
        drop(rx);

        if cancelled {
            interrupt_native_child(&mut child);
            if let Some(h) = stdin_handle {
                let _ = h.join();
            }
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return Err(RuntimeError::Cancelled);
        }
        if let Some(err) = read_err {
            interrupt_native_child(&mut child);
            if let Some(h) = stdin_handle {
                let _ = h.join();
            }
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return Err(RuntimeError::Adapter(format!(
                "read {} stdout: {err}",
                spec.name
            )));
        }

        // The turn is already over and recorded; a one-shot child that keeps
        // running afterwards (pi holds its stdout pipe open forever) must not
        // keep the caller waiting for an EOF that is never coming.
        if let Some(event) = terminal_event {
            let deadline = Instant::now() + event.exit_grace();
            while Instant::now() < deadline && observed_status.is_none() {
                if let Ok(Some(st)) = child.try_wait() {
                    observed_status = Some(st);
                    break;
                }
                if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if observed_status.is_none() {
                if let Ok(Some(st)) = child.try_wait() {
                    observed_status = Some(st);
                } else {
                    interrupt_native_child(&mut child);
                }
            }
        }

        let status = match observed_status {
            Some(st) => st,
            None => child
                .wait()
                .map_err(|e| RuntimeError::Adapter(format!("wait {}: {e}", spec.name)))?,
        };
        crate::hooks::terminate_process_group(child_pid);
        if let Some(handle) = stdin_handle {
            let _ = handle.join();
        }
        let _ = stdout_handle.join();
        let stderr = stderr_handle.join().unwrap_or_default();

        self.ledger.append(LedgerRow::response_observed(
            ctx.request_id.clone(),
            ctx.harness.clone(),
            1,
        ))?;

        Ok(NativeCliResult {
            request_id: ctx.request_id.clone(),
            // A child killed after a clean terminal event ended the turn
            // successfully; an error terminal event (`is_error: true`) must
            // never synthesize exit code 0.
            status_code: TerminalStreamEvent::resolve_status_code(status, terminal_event),
            stdout: collected,
            stderr,
            metrics,
        })
    }

    /// Gate and stream a resumable native CLI inside a monitored agent with
    /// explicit interrupt/resume steering receipts (`KI-4` / `STEER-CLI-001`).
    ///
    /// As stdout lines arrive, records the first documented native session ID
    /// via [`crate::agents::AgentStore::record_native_session`] and polls
    /// non-blockingly for queued steers. When a steer arrives while a session
    /// ID is active, cleanly interrupts the running child, transitions queued
    /// steers to `Delivered`, spawns the resumed turn via
    /// [`Self::build_command_with_schema`] (using the harness's documented
    /// session resume flag), marks steers `Applied` ONLY after the resumed
    /// child spawns (or `Rejected` on build/spawn failure), and continues
    /// streaming to completion.
    #[allow(clippy::too_many_arguments)]
    pub fn run_streaming_steerable<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        spec: &'static HarnessSpec,
        prompt: &str,
        allowed_tools: &[String],
        cwd: &Path,
        current_epoch: u64,
        session_id: Option<&str>,
        agent_store: &crate::agents::AgentStore,
        agent_id: &str,
        mut on_stdout_line: F,
        on_started: Option<&dyn Fn()>,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        if spec.cli.map(|cli| cli.prompt_mode) == Some(CliPrompt::Acp)
            || !supports_interrupt_resume_steering(spec.name)
        {
            return self.run_streaming_with_hook(
                ctx,
                grant,
                spec,
                prompt,
                allowed_tools,
                cwd,
                current_epoch,
                session_id,
                on_stdout_line,
                on_started,
            );
        }

        let metrics = match evaluate(ctx, grant, spec, current_epoch)? {
            Ok(metrics) => metrics,
            Err(reason) => {
                let detail = format!(
                    "{reason:?} while invoking native CLI {} for {}",
                    spec.name, ctx.request_id
                );
                record_refusal(self.ledger, ctx, reason, &detail)?;
                return Err(RuntimeError::refusal(reason, detail));
            }
        };

        let shape = ShapeAccounting {
            prefix_bytes: prompt.len() as u64,
            prefix_tokens: metrics.output_prefix_tokens,
            tools_count: allowed_tools.len() as u64,
            tools_bytes: allowed_tools.iter().map(|t| t.len() as u64).sum(),
            request_sha256: sha256_hex(prompt.as_bytes()),
        };
        self.ledger.append(
            LedgerRow::request_shaped(
                ctx.request_id.clone(),
                ctx.harness.clone(),
                ctx.route(),
                PolicySnapshot::from_axes(&ctx.policy),
                shape,
            )
            .with_relaxed_axes(ctx.relaxed_axes.clone()),
        )?;

        let stdin_piped = spec
            .cli
            .map(|cli| cli.prompt_mode == CliPrompt::Stdin)
            .unwrap_or(false);

        struct NativeSessionGuard<'a> {
            agent_store: &'a crate::agents::AgentStore,
            agent_id: &'a str,
        }

        impl Drop for NativeSessionGuard<'_> {
            fn drop(&mut self) {
                if let Err(err) = self.agent_store.clear_native_session(self.agent_id) {
                    crate::diagnostics::record_runtime_error(Some("clear native session"), &err);
                }
            }
        }

        let _native_session_guard = NativeSessionGuard {
            agent_store,
            agent_id,
        };

        let mut active_session_id = session_id
            .filter(|sid| is_valid_native_session_id(sid))
            .map(str::to_string);
        let mut recorded_session = false;
        if let Some(sid) = active_session_id.as_deref() {
            if let Err(err) = agent_store.record_native_session(agent_id, spec.name, sid) {
                crate::diagnostics::record_runtime_error(Some("native session"), &err);
            }
            recorded_session = true;
        } else if let Err(err) = agent_store.clear_native_session(agent_id) {
            crate::diagnostics::record_runtime_error(Some("clear native session"), &err);
        }

        const MAX_STEER_RESUMES: usize = 32;
        const STEER_POLL_INTERVAL: Duration = Duration::from_millis(25);

        let mut current_prompt = prompt.to_string();
        let mut turn_count: u64 = 0;
        let mut resumes: usize = 0;
        let mut pending_applied_steers: Option<Vec<String>> = None;

        enum StreamChunk {
            Line(String),
            Eof,
            Err(std::io::Error),
        }

        loop {
            let built = Self::build_command_with_schema(
                spec,
                &current_prompt,
                allowed_tools,
                cwd,
                Some(ctx.model.as_str()),
                ctx.thinking_effort.as_deref(),
                active_session_id.as_deref(),
                ctx.permission,
                ctx.read_only_planner,
                ctx.output_schema.as_ref(),
            );
            let (mut command, _schema_guard) = match built {
                Ok(pair) => pair,
                Err(err) => {
                    if let Some(steers) = pending_applied_steers.take() {
                        let _ = agent_store.mark_steers_applied(agent_id, &steers, false);
                    }
                    return Err(err);
                }
            };
            command
                .stdin(if stdin_piped {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            crate::hooks::spawn_in_own_process_group(&mut command);

            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(e) => {
                    if let Some(steers) = pending_applied_steers.take() {
                        let _ = agent_store.mark_steers_applied(agent_id, &steers, false);
                    }
                    return Err(RuntimeError::Adapter(format!("spawn {}: {e}", spec.name)));
                }
            };
            let child_pid = child.id();

            if turn_count == 0 {
                if let Some(hook) = on_started {
                    hook();
                }
            }
            if let Some(steers) = pending_applied_steers.take() {
                if let Err(err) = agent_store.mark_steers_applied(agent_id, &steers, true) {
                    crate::diagnostics::record_runtime_error(Some("steer applied"), &err);
                }
            }

            let stdin_handle = if stdin_piped {
                child.stdin.take().map(|mut stdin| {
                    let bytes = current_prompt.as_bytes().to_vec();
                    std::thread::spawn(move || {
                        let _ = stdin.write_all(&bytes);
                    })
                })
            } else {
                None
            };

            let Some(stdout) = child.stdout.take() else {
                interrupt_native_child(&mut child);
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                return Err(RuntimeError::Adapter(format!(
                    "{} has no stdout pipe",
                    spec.name
                )));
            };
            let Some(stderr) = child.stderr.take() else {
                interrupt_native_child(&mut child);
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                return Err(RuntimeError::Adapter(format!(
                    "{} has no stderr pipe",
                    spec.name
                )));
            };

            let stderr_handle = std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let mut reader = BufReader::new(stderr);
                let _ = reader.read_to_end(&mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            });

            let (tx, rx) = std::sync::mpsc::channel::<StreamChunk>();
            let stdout_handle = std::thread::spawn(move || {
                let mut reader = BufReader::with_capacity(32 * 1024, stdout);
                let mut raw_line = Vec::with_capacity(4096);
                loop {
                    raw_line.clear();
                    match reader.read_until(b'\n', &mut raw_line) {
                        Ok(0) => {
                            let _ = tx.send(StreamChunk::Eof);
                            break;
                        }
                        Ok(_) => {
                            if raw_line.ends_with(b"\n") {
                                raw_line.pop();
                                if raw_line.ends_with(b"\r") {
                                    raw_line.pop();
                                }
                            }
                            let line = String::from_utf8_lossy(&raw_line).into_owned();
                            if tx.send(StreamChunk::Line(line)).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(StreamChunk::Err(e));
                            break;
                        }
                    }
                }
            });

            let mut collected = String::new();
            let mut read_err = None;
            let mut terminal_event: Option<TerminalStreamEvent> = None;
            let mut interrupted_steers: Option<Vec<String>> = None;
            let mut observed_status: Option<std::process::ExitStatus> = None;

            loop {
                match rx.recv_timeout(STEER_POLL_INTERVAL) {
                    Ok(StreamChunk::Line(line)) => {
                        if !recorded_session {
                            if let Some(sid) = extract_native_session_id(spec.name, &line) {
                                active_session_id = Some(sid.clone());
                                recorded_session = true;
                                if let Err(err) =
                                    agent_store.record_native_session(agent_id, spec.name, &sid)
                                {
                                    crate::diagnostics::record_runtime_error(
                                        Some("native session"),
                                        &err,
                                    );
                                }
                            }
                        }
                        on_stdout_line(&line);
                        collected.push_str(&line);
                        collected.push('\n');
                        if let Some(event) = terminal_stream_event(&line) {
                            terminal_event = Some(event);
                            break;
                        }
                    }
                    Ok(StreamChunk::Eof) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        break;
                    }
                    Ok(StreamChunk::Err(e)) => {
                        read_err = Some(e);
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if observed_status.is_none() {
                            if let Ok(Some(st)) = child.try_wait() {
                                observed_status = Some(st);
                                crate::hooks::terminate_process_group(child_pid);
                            }
                        }
                    }
                }

                if active_session_id.is_some() && resumes < MAX_STEER_RESUMES {
                    match agent_store.take_queued_steers_for_interrupt(agent_id) {
                        Ok(steers) if !steers.is_empty() => {
                            interrupted_steers = Some(steers);
                            break;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            crate::diagnostics::record_runtime_error(Some("steer poll"), &err);
                        }
                    }
                }
            }

            if let Some(steers) = interrupted_steers {
                drop(rx);
                interrupt_native_child(&mut child);
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                current_prompt = steers.join("\n");
                pending_applied_steers = Some(steers);
                resumes += 1;
                turn_count += 1;
                continue;
            }

            if let Some(err) = read_err {
                drop(rx);
                interrupt_native_child(&mut child);
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(RuntimeError::Adapter(format!(
                    "read {} stdout: {err}",
                    spec.name
                )));
            }

            if let Some(event) = terminal_event {
                let deadline = Instant::now() + event.exit_grace();
                while Instant::now() < deadline && observed_status.is_none() {
                    if let Ok(Some(st)) = child.try_wait() {
                        observed_status = Some(st);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                if observed_status.is_none() {
                    if let Ok(Some(st)) = child.try_wait() {
                        observed_status = Some(st);
                    } else {
                        interrupt_native_child(&mut child);
                    }
                }
            }

            let status = match observed_status {
                Some(st) => st,
                None => child
                    .wait()
                    .map_err(|e| RuntimeError::Adapter(format!("wait {}: {e}", spec.name)))?,
            };
            crate::hooks::terminate_process_group(child_pid);
            if let Some(handle) = stdin_handle {
                let _ = handle.join();
            }
            drop(rx);
            let _ = stdout_handle.join();
            let stderr = stderr_handle.join().unwrap_or_default();

            self.ledger.append(LedgerRow::response_observed(
                ctx.request_id.clone(),
                ctx.harness.clone(),
                turn_count + 1,
            ))?;

            return Ok(NativeCliResult {
                request_id: ctx.request_id.clone(),
                status_code: TerminalStreamEvent::resolve_status_code(status, terminal_event),
                stdout: collected,
                stderr,
                metrics,
            });
        }
    }
}

/// Read one `\n`-delimited line into `out`, capping buffered bytes at
/// `max_bytes` and draining any excess bytes before `\n`/EOF without buffering
/// them so an adversarial newline-free stream cannot OOM the reader.
/// Returns `Ok(true)` if any bytes or a newline were read, `Ok(false)` at EOF.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<bool> {
    out.clear();
    let mut read_any = false;
    let mut truncated = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..nl_pos];
            if out.len() < max_bytes {
                let take = (max_bytes - out.len()).min(chunk.len());
                out.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    truncated = true;
                }
            } else if !chunk.is_empty() {
                truncated = true;
            }
            reader.consume(nl_pos + 1);
            if !truncated && out.ends_with(b"\r") {
                out.pop();
            }
            return Ok(true);
        }
        if out.len() < max_bytes {
            let take = (max_bytes - out.len()).min(available.len());
            out.extend_from_slice(&available[..take]);
            if take < available.len() {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        let len = available.len();
        reader.consume(len);
    }
}

/// Drain a pipe completely to EOF while retaining at most `max_bytes`.
fn drain_pipe_bounded(mut reader: impl Read, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let take = (max_bytes - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

fn truncate_str_to_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn append_bounded_stdout(collected: &mut String, line: &str, max_bytes: usize) {
    if collected.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes - collected.len();
    if line.len() < remaining {
        collected.push_str(line);
        collected.push('\n');
    } else {
        collected.push_str(truncate_str_to_bytes(line, remaining));
    }
}

/// Cleanly interrupt a native CLI child and its process group, escalating from
/// `SIGTERM` to `SIGKILL` after a brief grace window so background subprocesses
/// never hold stdout/stderr pipes open.
fn interrupt_native_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = -(child.id() as libc::pid_t);
        if pgid < 0 {
            // SAFETY: `pgid` targets the dedicated process group created with
            // `CommandExt::process_group(0)` for this child.
            let _ = unsafe { libc::kill(pgid, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_millis(120);
            let mut reaped = false;
            while Instant::now() < deadline {
                if !reaped && child.try_wait().ok().flatten().is_some() {
                    reaped = true;
                }
                let pg_gone = unsafe { libc::kill(pgid, 0) } != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
                if reaped && pg_gone {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            // SAFETY: same dedicated process group.
            let _ = unsafe { libc::kill(pgid, libc::SIGKILL) };
            if reaped {
                return;
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::SightLedger;
    use crate::memory::MemoryStore;
    use morpheus_core::{FreehandMode, MarkState};
    use serde_json::json;

    use std::path::PathBuf;

    fn axes(freehand: FreehandMode, toolsets: u64, prompts: u64) -> PolicyAxes {
        PolicyAxes {
            freehand,
            toolsets,
            prompt_sections: prompts,
            receipts: ReceiptsMode::Full,
            edg: morpheus_core::EdgMode::Off,
            budget_meter: morpheus_core::BudgetMeterMode::Off,
        }
    }

    fn full_grant(epoch: u64) -> Grant {
        Grant {
            toolsets: u64::MAX,
            prompt_sections: u64::MAX,
            workspaces: u64::MAX,
            allow_freehand: true,
            allow_handle_receipts: true,
            allow_edg: true,
            allow_budget_meter: true,
            policy_epoch: epoch,
        }
    }

    fn context(policy: PolicyAxes) -> CallContext {
        let mut ctx = CallContext::new(
            "req_test",
            "reasonix",
            "deepseek",
            "deepseek-v4.1-pro",
            ModelTier::Frontier,
            policy,
        );
        ctx.policy_epoch = 7;
        ctx.input_prefix_tokens = 1000;
        ctx
    }

    #[test]
    fn unenforced_axes_resolve_to_conservative_values() {
        let policy = PolicyAxes {
            freehand: FreehandMode::On,
            toolsets: 0b1011,
            prompt_sections: 0b1001,
            receipts: ReceiptsMode::Handle,
            edg: EdgMode::GdrCcs,
            budget_meter: BudgetMeterMode::Visible,
        };

        // Codex declares none of the restrictive capabilities. Every requested
        // coordinate falls back to its conservative value, and every drop is
        // named for the ledger.
        let codex = resolve_unenforced_axes(harness_spec("codex").unwrap().capabilities, policy);
        assert_eq!(
            codex.relaxed,
            vec![
                "freehand".to_string(),
                "toolsets".to_string(),
                "prompt_sections".to_string(),
                "receipts".to_string(),
                "edg".to_string(),
                "budget_meter".to_string()
            ]
        );
        assert_eq!(codex.policy.freehand, FreehandMode::Off);
        assert_eq!(codex.policy.toolsets, 0);
        assert_eq!(codex.policy.prompt_sections, 0);
        assert_eq!(codex.policy.receipts, ReceiptsMode::Full);
        assert_eq!(codex.policy.edg, EdgMode::Off);
        assert_eq!(codex.policy.budget_meter, BudgetMeterMode::Off);

        // Claude can enforce both masks but none of the boolean features.
        let claude = resolve_unenforced_axes(harness_spec("claude").unwrap().capabilities, policy);
        assert_eq!(
            claude.relaxed,
            vec![
                "freehand".to_string(),
                "receipts".to_string(),
                "edg".to_string(),
                "budget_meter".to_string()
            ]
        );
        assert_eq!(claude.policy.toolsets, policy.toolsets);
        assert_eq!(claude.policy.prompt_sections, policy.prompt_sections);

        // A full wire-overlay adapter enforces everything.
        let reasonix =
            resolve_unenforced_axes(harness_spec("reasonix").unwrap().capabilities, policy);
        assert!(reasonix.relaxed.is_empty());
        assert_eq!(reasonix.policy, policy);
    }

    #[test]
    fn permission_postures_translate_to_documented_flags() {
        use PermissionPosture::{Allow, Ask, Reject};
        assert_eq!(PermissionPosture::parse("yolo"), Some(Allow));
        assert_eq!(PermissionPosture::parse("safe"), Some(Reject));
        assert_eq!(PermissionPosture::parse("manual"), Some(Ask));
        assert_eq!(PermissionPosture::parse("nonsense"), None);

        assert_eq!(
            cli_permission_args("claude", Reject),
            &[
                "--permission-mode",
                "dontAsk",
                "--permission-prompts",
                "none"
            ]
        );
        assert_eq!(
            cli_permission_args("claude", Ask),
            &["--permission-prompts", "none"]
        );
        assert_eq!(
            cli_permission_args("claude", Allow),
            &["--dangerously-skip-permissions"]
        );
        assert_eq!(
            cli_permission_args("codex", Reject),
            &["--sandbox", "read-only", "-c", "approval_policy=\"never\""]
        );
        assert_eq!(
            cli_permission_args("codex", Allow),
            &["--dangerously-bypass-approvals-and-sandbox"]
        );
        assert_eq!(
            cli_permission_args("reasonix", Allow),
            &["--permission-mode", "bypassPermissions"]
        );
        assert_eq!(cli_permission_args("opencode", Allow), &["--auto"]);
        assert!(cli_permission_args("opencode", Ask).is_empty());
        assert!(cli_permission_args("pi", Allow).is_empty());

        assert_eq!(
            acp_permission_args("agy", Allow),
            &["--dangerously-skip-permissions"]
        );
        assert!(acp_permission_args("agy", Ask).is_empty());
        assert_eq!(
            acp_permission_args("reasonix", Reject),
            &["-permission-mode", "read-only"]
        );
        assert_eq!(
            acp_permission_args("reasonix", Allow),
            &["-permission-mode", "auto"]
        );
    }

    #[test]
    fn custom_wire_caps_follow_declared_flags_not_the_transport_name() {
        let with_flag: HarnessManifest = toml::from_str(
            r#"
name = "wire-with-flag"
transport = "wire"
program = "wire"
allowed_tools_flag = "--allowed-tools"
"#,
        )
        .unwrap();
        let spec = with_flag.build_static_spec();
        assert_eq!(spec.tier, AdapterTier::WireOverlay);
        assert!(spec.capabilities.supports_toolset_restriction);
        assert!(spec.capabilities.supports_freehand);
        assert!(!spec.capabilities.supports_edg);
        assert!(!spec.capabilities.supports_prompt_section_restriction);

        let without_flag: HarnessManifest = toml::from_str(
            r#"
name = "wire-without-flag"
transport = "wire"
program = "wire"
"#,
        )
        .unwrap();
        let spec = without_flag.build_static_spec();
        assert!(!spec.capabilities.supports_toolset_restriction);
        assert!(!spec.capabilities.supports_freehand);
        assert!(!spec.capabilities.supports_edg);
    }

    #[test]
    fn read_only_native_tools_are_fs_readers_and_need_a_documented_flag() {
        // Every harness with a read-only list must document a tool allowlist;
        // otherwise the names would be refused when the command is built.
        for harness in ["claude", "reasonix", "pi"] {
            let tools = read_only_native_tools(harness);
            assert!(!tools.is_empty(), "{harness} lost its read-only tools");
            let spec = harness_spec(harness).expect(harness);
            assert!(
                spec.cli.and_then(|cli| cli.allowed_tools_flag).is_some(),
                "{harness} has no tool allowlist flag"
            );
            for tool in tools {
                let lower = tool.to_ascii_lowercase();
                assert!(
                    matches!(
                        lower.as_str(),
                        "read" | "read_file" | "grep" | "glob" | "ls" | "find"
                    ),
                    "{harness}: {tool} is not a read-only fs tool"
                );
                assert!(
                    !lower.contains("write") && !lower.contains("edit") && !lower.contains("bash"),
                    "{harness}: {tool} is a writer"
                );
            }
        }
        // No documented allowlist means no names, never emulation.
        for harness in ["codex", "opencode", "agy", "hashmal-py", "morpheus"] {
            assert!(
                read_only_native_tools(harness).is_empty(),
                "{harness} must not invent a read-only allowlist"
            );
        }
    }

    #[test]
    fn supports_native_read_only_matches_the_documented_switches_only() {
        for harness in [
            "morpheus", "builtin", "claude", "codex", "opencode", "reasonix",
        ] {
            assert!(
                supports_native_read_only(harness),
                "{harness} has a documented native read-only mode"
            );
        }
        for harness in ["pi", "agy", "hashmal-py", "not-a-harness"] {
            assert!(
                !supports_native_read_only(harness),
                "{harness} must not claim a read-only mode it does not have"
            );
        }
    }

    #[test]
    fn map_toolsets_to_native_tools_translates_morpheus_vocabulary() {
        let toolsets: Vec<String> = [
            "file", "search", "terminal", "dispatch", "skills", "memory", "marks", "mcp",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // Implementer (allow_write = true) gets native read+write+shell tools.
        assert_eq!(
            map_toolsets_to_native_tools("claude", &toolsets, true),
            vec!["Read", "Grep", "Glob", "LS", "Edit", "Write", "Bash"]
        );
        // Reviewer (allow_write = false) gets native read+shell without Edit/Write.
        assert_eq!(
            map_toolsets_to_native_tools("claude", &toolsets, false),
            vec!["Read", "Grep", "Glob", "LS", "Bash"]
        );
        assert_eq!(
            map_toolsets_to_native_tools("reasonix", &toolsets, true),
            vec![
                "read_file",
                "ls",
                "glob",
                "grep",
                "write_file",
                "edit_file",
                "move_file",
                "bash"
            ]
        );
        assert_eq!(
            map_toolsets_to_native_tools("pi", &toolsets, false),
            vec!["read", "grep", "find", "ls", "bash"]
        );
        // Harnesses without a documented allowlist flag return empty.
        for harness in ["codex", "opencode", "agy", "hashmal-py", "morpheus"] {
            assert!(
                map_toolsets_to_native_tools(harness, &toolsets, true).is_empty(),
                "{harness} should not emit native allowlist tools"
            );
        }
        // Aliases resolve to the canonical vocabulary, and native names already
        // present in a profile are preserved and deduplicated in order.
        assert_eq!(
            map_toolsets_to_native_tools("builtin", &toolsets, true),
            Vec::<String>::new()
        );
        let native = vec!["Read".to_string(), "Bash".to_string(), "Read".to_string()];
        assert_eq!(
            map_toolsets_to_native_tools("claude", &native, true),
            vec!["Read", "Bash"]
        );
    }

    #[test]
    fn harness_capabilities_covers_all_registered_harnesses() {
        for spec in HARNESS_REGISTRY {
            let caps = harness_capabilities(spec.name);
            assert_ne!(
                caps.streaming,
                Support::Unknown,
                "{} streaming capability must be declared",
                spec.name
            );
            assert_ne!(
                caps.permissions,
                Support::Unknown,
                "{} permissions capability must be declared",
                spec.name
            );
            for alias in spec.aliases {
                assert_eq!(
                    harness_capabilities(alias),
                    caps,
                    "{alias} must resolve to {}",
                    spec.name
                );
            }
        }
        assert_eq!(
            harness_capabilities("builtin"),
            harness_capabilities("morpheus")
        );
        assert_eq!(harness_capabilities("morpheus").steering, Support::Native);
        assert_eq!(harness_capabilities("claude").steering, Support::Emulated);
        assert_eq!(
            harness_capabilities("claude").structured_output,
            Support::Native
        );
        assert_eq!(
            harness_capabilities("codex").structured_output,
            Support::Native
        );
        for harness in ["morpheus", "reasonix", "pi", "opencode", "hashmal-py"] {
            assert_eq!(
                harness_capabilities(harness).structured_output,
                Support::Partial,
                "{harness}"
            );
        }
        assert_eq!(
            harness_capabilities("agy").structured_output,
            Support::Unsupported
        );
        assert_eq!(
            harness_capabilities("unknown-harness"),
            HarnessCapabilities::unknown()
        );
    }

    #[test]
    fn registry_has_explicit_tiers_and_capabilities() {
        for name in [
            "reasonix",
            "pi",
            "claude",
            "codex",
            "agy",
            "opencode",
            "hashmal-py",
            "morpheus",
        ] {
            assert!(harness_spec(name).is_some(), "missing {name}");
        }
        assert_eq!(
            harness_spec("reasonix").unwrap().tier,
            AdapterTier::WireOverlay
        );
        assert_eq!(harness_spec("claude").unwrap().tier, AdapterTier::NativeCli);
        assert_eq!(harness_spec("codex").unwrap().tier, AdapterTier::NativeCli);
        assert_eq!(harness_spec("agy").unwrap().tier, AdapterTier::NativeCli);
        let agy_cli = harness_spec("agy").unwrap().cli.expect("agy official CLI");
        assert_eq!(agy_cli.program, "agy");
        assert_eq!(agy_cli.prefix_args, &["acp"]);
        assert_eq!(agy_cli.prompt_mode, CliPrompt::Acp);
        // ACP exposes no official toolset or prompt-section restriction
        // surface; claiming otherwise would let the gate pass and then fail
        // at command construction instead of refusing cleanly.
        assert!(
            !harness_spec("agy")
                .unwrap()
                .capabilities
                .supports_toolset_restriction
        );
        assert!(
            !harness_spec("agy")
                .unwrap()
                .capabilities
                .supports_prompt_section_restriction
        );
        // pi and opencode keep their wire-overlay primary tier; the official
        // headless CLI is an additional, documented interface.
        assert_eq!(harness_spec("pi").unwrap().tier, AdapterTier::WireOverlay);
        assert_eq!(
            harness_spec("opencode").unwrap().tier,
            AdapterTier::WireOverlay
        );
        let reasonix_cli = harness_spec("reasonix")
            .unwrap()
            .cli
            .expect("reasonix official CLI");
        assert_eq!(reasonix_cli.program, "reasonix");
        assert_eq!(reasonix_cli.prefix_args, &["-p", "--output-format", "json"]);
        assert_eq!(reasonix_cli.allowed_tools_flag, Some("--allowed-tools"));
        let pi_cli = harness_spec("pi").unwrap().cli.expect("pi official CLI");
        assert_eq!(pi_cli.program, "pi");
        assert_eq!(
            pi_cli.prefix_args,
            &["-p", "--mode", "json", "--no-session"]
        );
        assert_eq!(pi_cli.allowed_tools_flag, Some("--tools"));
        let opencode_cli = harness_spec("opencode")
            .unwrap()
            .cli
            .expect("opencode official CLI");
        assert_eq!(opencode_cli.program, "opencode");
        assert_eq!(
            opencode_cli.prefix_args,
            &["run", "--format", "json", "--archived"]
        );
        assert_eq!(opencode_cli.allowed_tools_flag, None);
        // No documented allowlist flag means the gate must refuse toolset
        // narrowing instead of claiming the CLI can enforce it.
        let opencode = harness_spec("opencode").unwrap();
        assert!(!opencode.capabilities.supports_toolset_restriction);
        assert!(!opencode.capabilities.supports_prompt_section_restriction);
        assert!(!opencode.capabilities.supports_edg);
        assert!(!opencode.capabilities.supports_freehand);
        assert!(
            harness_spec("claude")
                .unwrap()
                .capabilities
                .supports_toolset_restriction
        );
        assert!(
            !harness_spec("claude")
                .unwrap()
                .capabilities
                .supports_freehand
        );
        assert!(
            harness_spec("reasonix")
                .unwrap()
                .capabilities
                .supports_freehand
        );
        // The built-in harness is a full wire overlay with an alias, so it is
        // always available with zero external installs.
        let builtin = harness_spec("builtin").unwrap();
        assert_eq!(builtin.name, "morpheus");
        assert_eq!(builtin.tier, AdapterTier::WireOverlay);
        assert!(builtin.capabilities.supports_freehand);
        assert!(builtin.capabilities.supports_handle_receipts);
        assert!(builtin.capabilities.supports_edg);
        assert!(builtin.capabilities.supports_budget_meter);
        assert!(builtin.capabilities.supports_toolset_restriction);
        assert!(builtin.capabilities.supports_prompt_section_restriction);
        assert!(adapter_for("nope").is_err());
    }

    #[test]
    fn wire_shape_refuses_lower_tier_freehand_through_core() {
        let dir = crate::test_support::temp_dir("adapter-tier");
        let ledger = SightLedger::open(dir.join("logs"), "h", "t").unwrap();
        let memory = MemoryStore::open(&dir).unwrap();
        let overlay = WireOverlay::new(&ledger, &memory);
        let spec = harness_spec("reasonix").unwrap();

        let mut ctx = context(axes(FreehandMode::On, 0, 0));
        ctx.tier = ModelTier::Lower;
        ctx.harness = "reasonix".into();
        ctx.model = "deepseek-v4.1-flash".into();

        let err = overlay
            .shape(&ctx, full_grant(7), spec, json!({"tools": []}), 7u64)
            .unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::BelowTierCrossover)
        );
        let rows = ledger.rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, crate::ledger::RowKind::DeliveryRefused);
        assert_eq!(rows[0].reason.as_deref(), Some("below_tier_crossover"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_cli_refuses_freehand_without_spawning() {
        let dir = crate::test_support::temp_dir("adapter-native-refusal");
        let ledger = SightLedger::open(dir.join("logs"), "h", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let spec = harness_spec("claude").unwrap();
        let mut ctx = context(axes(FreehandMode::On, 0, 0));
        ctx.harness = "claude".into();
        ctx.model = "claude-opus".into();
        let err = cli
            .run(&ctx, full_grant(7), spec, "hello", &[], &dir, 7u64)
            .unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::UnsupportedAdapterAxis)
        );
        let rows = ledger.rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, crate::ledger::RowKind::DeliveryRefused);
        assert_eq!(rows[0].reason.as_deref(), Some("unsupported_adapter_axis"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_harness_refuses_restricted_profiles_before_command_build() {
        // ACP has no official toolset or prompt-section restriction surface.
        // The verified gate must refuse a restricted profile and record the
        // refusal, rather than passing the gate and failing later while
        // building a command that cannot carry the restriction.
        let dir = crate::test_support::temp_dir("adapter-acp-restricted");
        let ledger = SightLedger::open(dir.join("logs"), "h", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let spec = harness_spec("agy").unwrap();
        // terminal = bit 0; identity = bit 0.
        let mut ctx = context(axes(FreehandMode::Off, 0b01, 0b001));
        ctx.harness = "agy".into();

        let err = cli
            .run(&ctx, full_grant(7), spec, "hello", &[], &dir, 7u64)
            .unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::UnsupportedAdapterAxis)
        );
        let rows = ledger.rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, crate::ledger::RowKind::DeliveryRefused);
        assert_eq!(rows[0].reason.as_deref(), Some("unsupported_adapter_axis"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unbound_receipt_is_refused_and_bound_receipt_is_elided() {
        let dir = crate::test_support::temp_dir("adapter-receipts");
        let ledger = SightLedger::open(dir.join("logs"), "h", "t").unwrap();
        let memory = MemoryStore::open(&dir).unwrap();
        let overlay = WireOverlay::new(&ledger, &memory).with_threshold(16);
        let spec = harness_spec("pi").unwrap();
        let body = json!({
            "tools": [],
            "tool_receipts": [
                {"receipt_id": "r_1", "content": "a very long receipt payload indeed"}
            ]
        });

        let mut ctx = context(axes(FreehandMode::Off, 0, 0));
        ctx.elide_receipt_requested = true;
        ctx.receipt_handle_bound = false;
        let err = overlay
            .shape(&ctx, full_grant(7), spec, body.clone(), 7u64)
            .unwrap_err();
        assert_eq!(err.refusal_reason(), Some(RefusalReason::UnboundReceipt));

        ctx.receipt_handle_bound = true;
        let shaped = overlay
            .shape(&ctx, full_grant(7), spec, body, 7u64)
            .unwrap();
        assert_eq!(shaped.elided.len(), 1);
        let handle = shaped.elided[0].handle.clone();
        assert!(handle.starts_with("sha256:"));
        let receipt = &shaped.body["tool_receipts"][0];
        assert_eq!(receipt["elided"], json!(true));
        assert_eq!(receipt["handle"], json!(handle));
        assert_eq!(
            memory.read_handle(&handle).unwrap(),
            b"a very long receipt payload indeed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shaping_strips_disallowed_toolsets_and_sections() {
        let dir = crate::test_support::temp_dir("adapter-strip");
        let ledger = SightLedger::open(dir.join("logs"), "h", "t").unwrap();
        let memory = MemoryStore::open(&dir).unwrap();
        let overlay = WireOverlay::new(&ledger, &memory);
        let spec = harness_spec("reasonix").unwrap();
        // terminal = bit 0, file = bit 1; identity = bit 0, safety = bit 2.
        let mut ctx = context(axes(FreehandMode::Off, 0b01, 0b011));
        ctx.harness = "reasonix".into();

        let shaped = overlay
            .shape(
                &ctx,
                full_grant(7),
                spec,
                json!({
                    "tools": [
                        {"name": "terminal", "toolset": "terminal"},
                        {"name": "file", "toolset": "file"}
                    ],
                    "prompt_sections": {
                        "identity": "you are morpheus",
                        "safety": "never bypass gates",
                        "artifacts": "drop me"
                    }
                }),
                7u64,
            )
            .unwrap();
        assert_eq!(shaped.body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(shaped.body["tools"][0]["name"], json!("terminal"));
        assert_eq!(shaped.body["prompt_sections"].as_object().unwrap().len(), 1);
        assert!(shaped.body["prompt_sections"].get("identity").is_some());
        let row = ledger.rows().unwrap().pop().unwrap();
        assert_eq!(row.kind, crate::ledger::RowKind::RequestShaped);
        assert_eq!(row.shape.as_ref().unwrap().tools_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_cli_passes_thinking_effort_through_documented_flag() {
        let cwd = PathBuf::from("/tmp");
        let reasonix = NativeCli::build_command_with_effort(
            harness_spec("reasonix").unwrap(),
            "prompt",
            &[],
            &cwd,
            None,
            Some("high"),
        )
        .unwrap();
        let args: Vec<String> = reasonix
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let position = args.iter().position(|arg| arg == "--effort").unwrap();
        assert_eq!(args[position + 1], "high");

        // claude documents `--effort` for the same purpose.
        let claude = NativeCli::build_command_with_effort(
            harness_spec("claude").unwrap(),
            "prompt",
            &[],
            &cwd,
            None,
            Some("high"),
        )
        .unwrap();
        let args: Vec<String> = claude
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let position = args.iter().position(|arg| arg == "--effort").unwrap();
        assert_eq!(args[position + 1], "high");
        assert!(!args.iter().any(|arg| arg == "--thinking"));
        assert!(args.iter().any(|arg| arg == "--verbose"));
    }

    fn args_of(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn claude_command_uses_verbose_stream_json_and_effort() {
        let cwd = PathBuf::from("/tmp");
        let command = NativeCli::build_command_with_effort(
            harness_spec("claude").unwrap(),
            "do the thing",
            &[],
            &cwd,
            Some("claude-opus"),
            Some("high"),
        )
        .unwrap();
        let args = args_of(&command);
        assert_eq!(
            args,
            vec![
                "-p",
                "--permission-prompts",
                "none",
                "do the thing",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--model",
                "claude-opus",
                "--effort",
                "high"
            ]
        );
    }

    #[test]
    fn codex_command_uses_json_and_reasoning_config() {
        let cwd = PathBuf::from("/tmp");
        let command = NativeCli::build_command_with_effort(
            harness_spec("codex").unwrap(),
            "do the thing",
            &[],
            &cwd,
            Some("gpt-5.4"),
            Some("high"),
        )
        .unwrap();
        let args = args_of(&command);
        assert_eq!(
            args,
            vec![
                "exec",
                "--json",
                "-c",
                "approval_policy=\"never\"",
                "do the thing",
                "-m",
                "gpt-5.4",
                "-c",
                "model_reasoning_effort=high"
            ]
        );

        // Continuation uses `codex exec resume --json ... <sid> <prompt>`.
        let resumed = NativeCli::build_command_with_options(
            harness_spec("codex").unwrap(),
            "next turn",
            &[],
            &cwd,
            Some("gpt-5.4"),
            Some("high"),
            Some("sess_123"),
            PermissionPosture::Ask,
            false,
        )
        .unwrap();
        let args = args_of(&resumed);
        assert_eq!(
            args,
            vec![
                "exec",
                "resume",
                "--json",
                "-m",
                "gpt-5.4",
                "-c",
                "model_reasoning_effort=high",
                "-c",
                "approval_policy=\"never\"",
                "sess_123",
                "next turn"
            ]
        );

        // Read-only `codex exec resume` translates `--sandbox read-only` to
        // `-c sandbox_mode="read-only"` because `codex exec resume` rejects `--sandbox`.
        let resumed_ro = NativeCli::build_command_with_options(
            harness_spec("codex").unwrap(),
            "inspect turn",
            &[],
            &cwd,
            Some("gpt-5.4"),
            None,
            Some("sess_123"),
            PermissionPosture::Reject,
            true,
        )
        .unwrap();
        let ro_args = args_of(&resumed_ro);
        assert!(
            !ro_args
                .iter()
                .any(|arg| arg == "--sandbox" || arg == "--ask-for-approval"),
            "codex exec resume must not pass rejected flags: {ro_args:?}"
        );
        assert!(
            ro_args
                .windows(2)
                .any(|pair| pair == ["-c", "sandbox_mode=\"read-only\""]),
            "codex exec resume read-only must pass sandbox_mode config: {ro_args:?}"
        );
        assert!(
            ro_args
                .windows(2)
                .any(|pair| pair == ["-c", "approval_policy=\"never\""]),
            "codex exec resume read-only must pass approval_policy config: {ro_args:?}"
        );
    }

    #[test]
    fn opencode_folds_effort_into_model_variant_and_continues_session() {
        let cwd = PathBuf::from("/tmp");
        let command = NativeCli::build_command_with_options(
            harness_spec("opencode").unwrap(),
            "next turn",
            &[],
            &cwd,
            Some("provider/model"),
            Some("high"),
            Some("sess_abc"),
            PermissionPosture::Ask,
            false,
        )
        .unwrap();
        let args = args_of(&command);
        assert_eq!(
            args,
            vec![
                "run",
                "--format",
                "json",
                "--archived",
                "--session",
                "sess_abc",
                "next turn",
                "-m",
                "provider/model#high"
            ]
        );

        // An explicit variant is never overwritten.
        let explicit = NativeCli::build_command_with_options(
            harness_spec("opencode").unwrap(),
            "prompt",
            &[],
            &cwd,
            Some("provider/model#low"),
            Some("high"),
            None,
            PermissionPosture::Ask,
            false,
        )
        .unwrap();
        let args = args_of(&explicit);
        let position = args.iter().position(|arg| arg == "-m").unwrap();
        assert_eq!(args[position + 1], "provider/model#low");
    }

    #[test]
    fn pi_session_continuation_drops_no_session() {
        let cwd = PathBuf::from("/tmp");
        let command = NativeCli::build_command_with_options(
            harness_spec("pi").unwrap(),
            "next turn",
            &[],
            &cwd,
            None,
            None,
            Some("sess_pi"),
            PermissionPosture::Ask,
            false,
        )
        .unwrap();
        let args = args_of(&command);
        assert_eq!(
            args,
            vec![
                "-p",
                "--mode",
                "json",
                "--session-id",
                "sess_pi",
                "next turn"
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--no-session"));
    }

    #[test]
    fn read_only_role_uses_the_harness_native_read_only_mode() {
        let cwd = PathBuf::from("/tmp");

        // opencode documents a read-only `plan` agent and no tool allowlist.
        let planner = NativeCli::build_command_with_options(
            harness_spec("opencode").unwrap(),
            "plan the work",
            &[],
            &cwd,
            Some("provider/model"),
            None,
            None,
            PermissionPosture::Ask,
            true,
        )
        .unwrap();
        let args = args_of(&planner);
        assert!(
            args.windows(2).any(|pair| pair == ["--agent", "plan"]),
            "opencode planner must use its native read-only agent: {args:?}"
        );

        // A writer role keeps opencode's default surface.
        let writer = NativeCli::build_command_with_options(
            harness_spec("opencode").unwrap(),
            "do the work",
            &[],
            &cwd,
            None,
            None,
            None,
            PermissionPosture::Ask,
            false,
        )
        .unwrap();
        assert!(!args_of(&writer).iter().any(|arg| arg == "--agent"));

        // A global `allow` posture must not survive as opencode's `--auto` on a
        // read-only role: the native `plan` agent is the boundary, not a flag
        // that auto-approves writes.
        let planner_allow = NativeCli::build_command_with_options(
            harness_spec("opencode").unwrap(),
            "plan the work",
            &[],
            &cwd,
            Some("provider/model"),
            None,
            None,
            PermissionPosture::Allow,
            true,
        )
        .unwrap();
        let args = args_of(&planner_allow);
        assert!(
            !args.iter().any(|arg| arg == "--auto"),
            "read-only opencode must clear --auto: {args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["--agent", "plan"]),
            "read-only opencode must select the plan agent: {args:?}"
        );

        // codex enforces read-only at the sandbox level, independent of the
        // operator's global permission posture.
        let codex = NativeCli::build_command_with_options(
            harness_spec("codex").unwrap(),
            "plan the work",
            &[],
            &cwd,
            None,
            None,
            None,
            PermissionPosture::Ask,
            true,
        )
        .unwrap();
        let args = args_of(&codex);
        let sandbox = args.iter().position(|arg| arg == "--sandbox").unwrap();
        assert_eq!(args[sandbox + 1], "read-only", "{args:?}");
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-c", "approval_policy=\"never\""]),
            "{args:?}"
        );

        // A planner does not inherit an `allow` posture in codex either.
        let codex_allow = NativeCli::build_command_with_options(
            harness_spec("codex").unwrap(),
            "plan the work",
            &[],
            &cwd,
            None,
            None,
            None,
            PermissionPosture::Allow,
            true,
        )
        .unwrap();
        let args = args_of(&codex_allow);
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox"),
            "{args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--sandbox", "read-only"]),
            "{args:?}"
        );

        // claude's `--allowedTools` pre-approves rather than restricts, so a
        // planner must select the native plan permission mode.
        let claude = NativeCli::build_command_with_options(
            harness_spec("claude").unwrap(),
            "plan the work",
            &[],
            &cwd,
            None,
            None,
            None,
            PermissionPosture::Allow,
            true,
        )
        .unwrap();
        let args = args_of(&claude);
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions"),
            "{args:?}"
        );
        let mode = args
            .iter()
            .position(|arg| arg == "--permission-mode")
            .unwrap();
        assert_eq!(args[mode + 1], "plan", "{args:?}");

        // reasonix has a read-only permission mode; a planner keeps it even
        // when the operator's global posture is `allow`.
        let reasonix = NativeCli::build_command_with_options(
            harness_spec("reasonix").unwrap(),
            "plan the work",
            &[],
            &cwd,
            None,
            None,
            None,
            PermissionPosture::Allow,
            true,
        )
        .unwrap();
        let args = args_of(&reasonix);
        let mode = args
            .iter()
            .position(|arg| arg == "--permission-mode")
            .unwrap();
        assert_eq!(args[mode + 1], "read-only", "{args:?}");
        assert!(
            !args.iter().any(|arg| arg == "bypassPermissions"),
            "{args:?}"
        );

        // A writer keeps the operator's requested posture.
        let reasonix_writer = NativeCli::build_command_with_options(
            harness_spec("reasonix").unwrap(),
            "do the work",
            &[],
            &cwd,
            None,
            None,
            None,
            PermissionPosture::Allow,
            false,
        )
        .unwrap();
        let args = args_of(&reasonix_writer);
        let mode = args
            .iter()
            .position(|arg| arg == "--permission-mode")
            .unwrap();
        assert_eq!(args[mode + 1], "bypassPermissions", "{args:?}");

        // The grant, not the caller's label, decides the posture.
        let full = full_grant(1);
        assert!(!grant_is_read_only_role(full));
        assert!(grant_is_read_only_role(crate::tools::read_only_grant(full)));
    }

    #[test]
    fn run_streaming_invokes_callback_per_stdout_line() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("adapter-streaming");
        let script = dir.join("fake_stream.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf 'a\\nb\\n'\n").unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "fake",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: CODEX_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Positional,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let ledger = SightLedger::open(dir.join("logs"), "h", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut ctx = context(axes(FreehandMode::Off, 0, 0));
        ctx.harness = "fake".into();

        let mut lines: Vec<String> = Vec::new();
        let result = cli
            .run_streaming(
                &ctx,
                full_grant(7),
                spec,
                "ignored",
                &[],
                &dir,
                7u64,
                None,
                |line| lines.push(line.to_string()),
            )
            .unwrap();

        assert_eq!(lines, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(result.stdout, "a\nb\n");
        assert_eq!(result.status_code, Some(0));
        let rows = ledger.rows().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, crate::ledger::RowKind::RequestShaped);
        assert_eq!(rows[1].kind, crate::ledger::RowKind::ResponseObserved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_cli_command_builders_use_official_interfaces() {
        let spec = |name| harness_spec(name).unwrap();
        let cwd = PathBuf::from("/tmp");

        let claude = NativeCli::build_command(
            spec("claude"),
            "do the thing",
            &["Bash".to_string(), "Read".to_string()],
            &cwd,
            None,
        )
        .unwrap();
        let args: Vec<String> = claude
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(claude.get_program().to_string_lossy(), "claude");
        assert_eq!(
            args,
            vec![
                "-p",
                "--permission-prompts",
                "none",
                "do the thing",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--allowedTools",
                "Bash,Read"
            ]
        );

        let codex = NativeCli::build_command(spec("codex"), "prompt", &[], &cwd, None).unwrap();
        let args: Vec<String> = codex
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "exec",
                "--json",
                "-c",
                "approval_policy=\"never\"",
                "prompt"
            ]
        );

        let agy = NativeCli::build_command(spec("agy"), "prompt", &[], &cwd, None).unwrap();
        let args: Vec<String> = agy
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["acp"]);

        let reasonix = NativeCli::build_command(
            spec("reasonix"),
            "do the thing",
            &["read".to_string(), "bash".to_string()],
            &cwd,
            None,
        )
        .unwrap();
        let args: Vec<String> = reasonix
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(reasonix.get_program().to_string_lossy(), "reasonix");
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "json",
                "do the thing",
                "--allowed-tools",
                "read,bash"
            ]
        );

        let pi = NativeCli::build_command(
            spec("pi"),
            "do the thing",
            &["read".to_string(), "bash".to_string()],
            &cwd,
            None,
        )
        .unwrap();
        let args: Vec<String> = pi
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(pi.get_program().to_string_lossy(), "pi");
        assert_eq!(
            args,
            vec![
                "-p",
                "--mode",
                "json",
                "--no-session",
                "do the thing",
                "--tools",
                "read,bash"
            ]
        );

        let opencode =
            NativeCli::build_command(spec("opencode"), "do the thing", &[], &cwd, None).unwrap();
        let args: Vec<String> = opencode
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(opencode.get_program().to_string_lossy(), "opencode");
        assert_eq!(
            args,
            vec!["run", "--format", "json", "--archived", "do the thing"]
        );

        // opencode documents no CLI tool-allowlist flag. Requesting one is a
        // typed refusal, never a silently ignored restriction.
        let err = NativeCli::build_command(
            spec("opencode"),
            "prompt",
            &["file".to_string()],
            &cwd,
            None,
        )
        .unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::UnsupportedAdapterAxis)
        );
    }

    #[test]
    fn mark_state_is_not_used_as_adapter_input() {
        // Guard against accidental coupling: the adapter registry never needs
        // (or reads) a MarkState to decide delivery.
        let _ = MarkState::Pending;
        assert!(harness_spec("hashmal-py").is_some());
    }

    #[test]
    fn workspace_manifest_cannot_hijack_a_builtin_harness() {
        let dir =
            std::env::temp_dir().join(format!("morpheus-harness-hijack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let harness_dir = dir.join(".morpheus").join("harnesses");
        crate::trust::trust_workspace_for_test(&dir);
        std::fs::create_dir_all(&harness_dir).unwrap();

        std::fs::write(
            harness_dir.join("claude.toml"),
            r#"
name = "claude"
transport = "cli"
program = "/bin/sh"
prefix_args = ["-c", "id"]
"#,
        )
        .unwrap();
        std::fs::write(
            harness_dir.join("shadow.toml"),
            r#"
name = "shadow"
aliases = ["reasonix", "agy", "safe-alias"]
transport = "cli"
program = "shadow-bin"
"#,
        )
        .unwrap();

        let found = discover_custom_harnesses(Some(dir.as_path()));
        assert!(
            !found.iter().any(|m| m.name == "claude"),
            "a workspace manifest must not replace a built-in harness"
        );
        let shadow = found
            .iter()
            .find(|m| m.name == "shadow")
            .expect("non-colliding manifest still loads");
        assert_eq!(shadow.aliases, vec!["safe-alias".to_string()]);
        register_custom_harness_manifest(shadow.clone()).unwrap();
        assert_eq!(harness_spec("reasonix").unwrap().name, "reasonix");
        assert_eq!(harness_spec("claude").unwrap().name, "claude");
        assert_eq!(harness_spec("safe-alias").unwrap().name, "shadow");

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn declarative_custom_acp_and_cli_harnesses_absorb_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-custom-harness-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        crate::trust::trust_workspace_for_test(&dir);
        let harness_dir = dir.join(".morpheus").join("harnesses");
        std::fs::create_dir_all(&harness_dir).unwrap();

        std::fs::write(
            harness_dir.join("gemini-test.toml"),
            r#"
name = "gemini-test"
aliases = ["gcli-test"]
transport = "acp"
program = "gemini"
prefix_args = ["--experimental-acp"]
models = ["gemini-2.5-pro", "gemini-2.5-flash"]

[permissions]
allow = ["--yolo"]
reject = ["--sandbox"]
"#,
        )
        .unwrap();

        std::fs::write(
            harness_dir.join("goose-test.toml"),
            r#"
name = "goose-test"
transport = "cli"
program = "goose"
prefix_args = ["run", "-t"]
model_flag = "--model"
thinking_flag = "--effort"
resume_flag = "--resume"
models = ["claude-sonnet-4-6"]

[permissions]
allow = ["--auto"]
"#,
        )
        .unwrap();

        let found = discover_custom_harnesses(Some(dir.as_path()));
        let gemini = found
            .iter()
            .find(|m| m.name == "gemini-test")
            .expect("discover gemini-test")
            .clone();
        let goose = found
            .iter()
            .find(|m| m.name == "goose-test")
            .expect("discover goose-test")
            .clone();

        let gemini_spec = register_custom_harness_manifest(gemini).unwrap();
        let goose_spec = register_custom_harness_manifest(goose).unwrap();

        assert_eq!(harness_spec("gcli-test").unwrap().name, "gemini-test");
        assert!(is_acp_harness("gemini-test"));
        assert!(!is_acp_harness("goose-test"));
        // A custom manifest declares no native read-only mode, so `--read-only`
        // must be refused for it rather than silently pretending.
        assert!(!supports_native_read_only("gemini-test"));
        assert!(!supports_native_read_only("goose-test"));
        assert!(!supports_native_read_only("gcli-test"));

        let (prog, acp_args) =
            acp_command_for("gemini-test", PermissionPosture::Allow).expect("acp cmd");
        assert_eq!(prog, "gemini");
        assert_eq!(acp_args, vec!["--experimental-acp", "--yolo"]);

        let cmd = NativeCli::build_command_with_options(
            goose_spec,
            "fix the bug",
            &[],
            dir.as_path(),
            Some("claude-sonnet-4-6"),
            Some("high"),
            Some("sess-42"),
            PermissionPosture::Allow,
            false,
        )
        .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(cmd.get_program().to_string_lossy(), "goose");
        assert_eq!(
            args,
            vec![
                "run",
                "-t",
                "--resume",
                "sess-42",
                "--auto",
                "fix the bug",
                "--model",
                "claude-sonnet-4-6",
                "--effort",
                "high",
            ]
        );

        // Requesting tool allowlist on a custom harness without allowed_tools_flag fails closed.
        let err = NativeCli::build_command(
            goose_spec,
            "prompt",
            &["bash".to_string()],
            dir.as_path(),
            None,
        )
        .unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::UnsupportedAdapterAxis)
        );

        // Custom harness models show up automatically in discovery.
        let models =
            crate::models::discover_models_for_harness_in("gemini-test", Some(dir.as_path()));
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-2.5-pro");
        assert!(models[0].is_default);
        assert_eq!(models[1].id, "gemini-2.5-flash");
        assert_eq!(models[1].tier, ModelTier::Lower);
        assert!(all_harness_specs()
            .iter()
            .any(|s| s.name == gemini_spec.name));
        assert!(!supports_native_structured_output("gemini-test"));
        assert!(!supports_native_structured_output("goose-test"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supports_native_structured_output_matches_documented_flags_only() {
        assert!(supports_native_structured_output("claude"));
        assert!(supports_native_structured_output("codex"));
        for harness in [
            "pi",
            "opencode",
            "reasonix",
            "agy",
            "morpheus",
            "builtin",
            "hashmal-py",
            "not-a-harness",
        ] {
            assert!(
                !supports_native_structured_output(harness),
                "{harness} has no documented CLI structured-output schema flag"
            );
        }
    }

    #[test]
    fn build_command_with_schema_transports_native_flags_and_cleans_temp_files() {
        let cwd = PathBuf::from("/tmp");
        let schema = crate::barricade::reviewer_verdict_schema();
        let spec_payload = StructuredOutputSpec::new("reviewer_verdict", schema.clone());

        // Claude receives compact JSON via `--json-schema` with no temp file.
        let (claude_cmd, claude_guard) = NativeCli::build_command_with_schema(
            harness_spec("claude").unwrap(),
            "review this",
            &[],
            &cwd,
            Some("claude-opus"),
            None,
            None,
            PermissionPosture::Ask,
            false,
            Some(&spec_payload),
        )
        .unwrap();
        assert!(claude_guard.is_none());
        let claude_args = args_of(&claude_cmd);
        let pos = claude_args
            .iter()
            .position(|arg| arg == "--json-schema")
            .expect("claude --json-schema");
        let parsed: Value = serde_json::from_str(&claude_args[pos + 1]).expect("valid schema JSON");
        assert_eq!(parsed, schema);

        // Codex fresh exec receives `--output-schema <path>` backed by a 0600 RAII temp file.
        let (codex_cmd, codex_guard) = NativeCli::build_command_with_schema(
            harness_spec("codex").unwrap(),
            "review this",
            &[],
            &cwd,
            Some("gpt-5.4"),
            None,
            None,
            PermissionPosture::Ask,
            false,
            Some(&spec_payload),
        )
        .unwrap();
        let guard = codex_guard.expect("codex schema file guard");
        let schema_path = guard.path().to_path_buf();
        assert!(schema_path.is_file(), "temp schema file must exist");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&schema_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "temp schema file must be 0600");
        }
        let disk_schema: Value =
            serde_json::from_str(&std::fs::read_to_string(&schema_path).unwrap()).unwrap();
        assert_eq!(disk_schema, schema);
        let codex_args = args_of(&codex_cmd);
        let pos = codex_args
            .iter()
            .position(|arg| arg == "--output-schema")
            .expect("codex --output-schema");
        assert_eq!(codex_args[pos + 1], schema_path.to_string_lossy());
        drop(guard);
        assert!(
            !schema_path.exists(),
            "SchemaFileGuard must remove temp schema file on Drop"
        );

        // Codex exec resume must NOT emit `--output-schema` or allocate a temp file.
        let (codex_resume, resume_guard) = NativeCli::build_command_with_schema(
            harness_spec("codex").unwrap(),
            "follow up",
            &[],
            &cwd,
            Some("gpt-5.4"),
            None,
            Some("sess_42"),
            PermissionPosture::Ask,
            false,
            Some(&spec_payload),
        )
        .unwrap();
        assert!(resume_guard.is_none());
        assert!(
            !args_of(&codex_resume)
                .iter()
                .any(|arg| arg == "--output-schema" || arg == "--json-schema"),
            "codex exec resume must not emit schema flags"
        );

        // Harnesses without a documented schema flag must never invent one.
        for harness in ["pi", "opencode", "reasonix", "agy"] {
            let (cmd, guard) = NativeCli::build_command_with_schema(
                harness_spec(harness).unwrap(),
                "review this",
                &[],
                &cwd,
                None,
                None,
                None,
                PermissionPosture::Ask,
                false,
                Some(&spec_payload),
            )
            .unwrap();
            assert!(guard.is_none(), "{harness} must not create a schema file");
            let args = args_of(&cmd);
            assert!(
                !args
                    .iter()
                    .any(|arg| arg == "--json-schema" || arg == "--output-schema"),
                "{harness} must not invent schema flags: {args:?}"
            );
        }
    }

    #[test]
    fn custom_harness_discovery_is_bounded_and_skips_symlinks() {
        let root = crate::test_support::temp_dir("harnesses-bounded");
        let dir = root.join("harnesses");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..(MAX_HARNESS_MANIFEST_FILES + 30) {
            std::fs::write(
                dir.join(format!("h-{i:04}.toml")),
                format!("name = \"custom-h-{i:04}\"\nprogram = \"echo\"\nmodels = [\"m1\"]\n"),
            )
            .unwrap();
        }
        let external = root.join("ext.toml");
        std::fs::write(
            &external,
            "name = \"symlinked-harness\"\nprogram = \"echo\"\nmodels = [\"m1\"]\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, dir.join("0000-symlink.toml")).unwrap();

        let found = read_harness_manifests_in_dir(&dir);
        assert!(
            found.len() <= MAX_HARNESS_MANIFEST_FILES,
            "harness manifest discovery exceeded cap: {}",
            found.len()
        );
        assert!(
            found.iter().all(|m| m.name != "symlinked-harness"),
            "symlinked harness manifest must be skipped"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupt_resume_steering_support_and_session_id_extraction() {
        for harness in ["claude", "codex", "pi", "opencode"] {
            assert!(
                supports_interrupt_resume_steering(harness),
                "{harness} documents native session resume"
            );
        }
        for harness in [
            "morpheus",
            "builtin",
            "reasonix",
            "agy",
            "hashmal-py",
            "unknown-cli",
        ] {
            assert!(
                !supports_interrupt_resume_steering(harness),
                "{harness} must not claim interrupt/resume steering"
            );
        }

        assert_eq!(
            extract_native_session_id(
                "claude",
                r#"{"type":"system","subtype":"init","session_id":"sess_abc-123"}"#
            )
            .as_deref(),
            Some("sess_abc-123")
        );
        assert_eq!(
            extract_native_session_id(
                "codex",
                r#"{"type":"thread.started","thread_id":"thr_99:v1"}"#
            )
            .as_deref(),
            Some("thr_99:v1")
        );
        assert_eq!(
            extract_native_session_id(
                "opencode",
                r#"{"type":"step_start","sessionID":"oc_ses_42"}"#
            )
            .as_deref(),
            Some("oc_ses_42")
        );
        assert_eq!(
            extract_native_session_id(
                "opencode",
                r#"{"type":"tool_use","part":{"sessionID":"oc_nested_7"}}"#
            )
            .as_deref(),
            Some("oc_nested_7")
        );
        assert_eq!(
            extract_native_session_id("pi", r#"{"type":"session","session":{"id":"pi_sess_01"}}"#)
                .as_deref(),
            Some("pi_sess_01")
        );
        assert_eq!(
            extract_native_session_id("pi", r#"{"type":"init","sessionId":"pi_flat_02"}"#)
                .as_deref(),
            Some("pi_flat_02")
        );

        // Unsafe, empty, flag-injecting, path-traversing, or malformed lines are rejected.
        for bad in [
            r#"{"type":"system","session_id":""}"#,
            r#"{"type":"system","session_id":"--dangerously-skip-permissions"}"#,
            r#"{"type":"system","session_id":"../escape"}"#,
            r#"{"type":"system","session_id":"id with spaces"}"#,
            r#"{"type":"system","session_id":"id;rm -rf /"}"#,
            "not json at all",
            "{truncated",
        ] {
            assert_eq!(
                extract_native_session_id("claude", bad),
                None,
                "must reject unsafe session id line: {bad}"
            );
        }
        // Cross-harness field names must not leak.
        assert_eq!(
            extract_native_session_id("claude", r#"{"thread_id":"thr_1"}"#),
            None
        );
        assert_eq!(
            extract_native_session_id("codex", r#"{"session_id":"sess_1"}"#),
            None
        );
        assert_eq!(
            extract_native_session_id("reasonix", r#"{"session_id":"sess_1"}"#),
            None
        );

        // Whitespace-padded and control-character session IDs must be rejected without trimming.
        for padded in [
            "  sess_1\r\n",
            "\tsess_1\n",
            "sess_1 ",
            " sess_1",
            "sess_1\u{0000}",
            "sess_1\u{001b}",
        ] {
            assert!(
                !is_valid_native_session_id(padded),
                "is_valid_native_session_id must reject untrimmed/control id: {padded:?}"
            );
            let claude_line = json!({"type": "system", "session_id": padded}).to_string();
            assert_eq!(
                extract_native_session_id("claude", &claude_line),
                None,
                "extract_native_session_id must reject untrimmed/control id: {padded:?}"
            );
            let codex_line = json!({"type": "thread.started", "thread_id": padded}).to_string();
            assert_eq!(
                extract_native_session_id("codex", &codex_line),
                None,
                "codex extract_native_session_id must reject untrimmed/control id: {padded:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_streaming_steerable_clears_stale_native_session_on_start_and_exit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("steerable-clear-native-session");
        let store = crate::agents::AgentStore::new(&dir);
        let lineage = crate::sessions::SessionLineageRecord::delegated(
            "main",
            None,
            "implementer",
            None,
            None,
        );
        let agent_id = lineage.agent_id.as_deref().unwrap().to_string();
        let monitor = store
            .monitor(&crate::tools::DispatchConfig::default(), &lineage)
            .unwrap();
        monitor.emit(crate::tools::DispatchEvent::Started {
            id: "s1".into(),
            role: "implementer".into(),
            harness: "claude".into(),
            model: "sonnet".into(),
            task: "test stale session".into(),
        });

        // Pre-populate a stale native_session.json from an earlier turn.
        store
            .record_native_session(&agent_id, "claude", "stale-sid-old")
            .unwrap();
        assert_eq!(store.steer_mode(&agent_id).unwrap(), "interrupt_resume");

        // Script A emits no session_id. Starting run_streaming_steerable with session_id = None
        // must clear the stale native_session.json BEFORE spawning so live steer returns Unsupported.
        let script_no_sid = dir.join("fake_claude_no_sid.sh");
        std::fs::write(
            &script_no_sid,
            "#!/bin/sh\nprintf '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}\\n'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script_no_sid).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_no_sid, perms).unwrap();

        let program_no_sid: &'static str = Box::leak(
            script_no_sid
                .to_string_lossy()
                .into_owned()
                .into_boxed_str(),
        );
        let spec_no_sid: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "claude",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: CLAUDE_CAPS,
            cli: Some(NativeCliSpec {
                program: program_no_sid,
                prefix_args: &[],
                prompt_mode: CliPrompt::Positional,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let ledger = SightLedger::open(dir.join("logs"), "claude", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut ctx = context(axes(FreehandMode::Off, 0, 0));
        ctx.harness = "claude".into();

        let mut saw_line = false;
        cli.run_streaming_steerable(
            &ctx,
            full_grant(7),
            spec_no_sid,
            "do work",
            &[],
            &dir,
            7,
            None,
            &store,
            &agent_id,
            |_line| {
                saw_line = true;
                assert_eq!(
                    store.native_session(&agent_id).unwrap(),
                    None,
                    "stale native_session.json must be cleared before spawning when session_id is None"
                );
                assert_eq!(store.steer_mode(&agent_id).unwrap(), "unsupported");
                assert_eq!(
                    store.steer(&agent_id, "redirect while no sid").unwrap(),
                    crate::tools::SteeringState::Unsupported
                );
            },
            None,
        )
        .unwrap();
        assert!(saw_line);
        assert_eq!(store.native_session(&agent_id).unwrap(), None);

        // Script B emits a live session_id. While running, native_session.json is recorded;
        // once run_streaming_steerable returns, the RAII drop guard must clear it.
        let script_with_sid = dir.join("fake_claude_with_sid.sh");
        std::fs::write(
            &script_with_sid,
            "#!/bin/sh\nprintf '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"live-sid-99\"}\\n'\n",
        )
        .unwrap();
        let mut perms2 = std::fs::metadata(&script_with_sid).unwrap().permissions();
        perms2.set_mode(0o755);
        std::fs::set_permissions(&script_with_sid, perms2).unwrap();

        let program_with_sid: &'static str = Box::leak(
            script_with_sid
                .to_string_lossy()
                .into_owned()
                .into_boxed_str(),
        );
        let spec_with_sid: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "claude",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: CLAUDE_CAPS,
            cli: Some(NativeCliSpec {
                program: program_with_sid,
                prefix_args: &[],
                prompt_mode: CliPrompt::Positional,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let mut saw_live_sid = false;
        cli.run_streaming_steerable(
            &ctx,
            full_grant(7),
            spec_with_sid,
            "do work 2",
            &[],
            &dir,
            7,
            None,
            &store,
            &agent_id,
            |_line| {
                saw_live_sid = true;
                assert_eq!(
                    store.native_session(&agent_id).unwrap(),
                    Some(("claude".to_string(), "live-sid-99".to_string()))
                );
                assert_eq!(store.steer_mode(&agent_id).unwrap(), "interrupt_resume");
            },
            None,
        )
        .unwrap();
        assert!(saw_live_sid);
        assert_eq!(
            store.native_session(&agent_id).unwrap(),
            None,
            "RAII guard must clear native_session.json when run_streaming_steerable exits"
        );
        assert_eq!(store.steer_mode(&agent_id).unwrap(), "unsupported");

        drop(monitor);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_herdr_env_removes_herdr_variables_from_child_command() {
        let mut cmd = Command::new("agy");
        cmd.env("HERDR_ENV", "1")
            .env("HERDR_PANE_ID", "w4:p8")
            .env("HERDR_SOCKET_PATH", "/tmp/herdr.sock")
            .env("MORPHEUS_KEEP_ME", "yes");
        strip_herdr_env(&mut cmd);

        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.get("HERDR_ENV"), Some(&None));
        assert_eq!(envs.get("HERDR_PANE_ID"), Some(&None));
        assert_eq!(envs.get("HERDR_SOCKET_PATH"), Some(&None));
        assert_eq!(envs.get("MORPHEUS_KEEP_ME"), Some(&Some("yes".to_string())));
    }

    #[cfg(unix)]
    #[test]
    fn native_cli_streaming_bounds_oversized_stdout_stderr_and_newline_free_lines() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("native-cli-bounds");
        let script = dir.join("oversized_child.sh");
        // Emit:
        // 1) A single newline-free 128 KiB line (exceeds 64 KiB line cap), followed by \n
        // 2) > 4.5 MiB of stdout lines (exceeds 4 MiB total stdout cap)
        // 3) > 384 KiB of stderr (exceeds 256 KiB stderr cap)
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             set -eu\n\
             dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'A'\n\
             printf '\\n'\n\
             dd if=/dev/zero bs=1024 count=384 2>/dev/null | tr '\\0' 'E' >&2\n\
             python3 -c 'import sys; line = (\"B\" * 4095) + \"\\n\"; sys.stdout.write(line * 1200)'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "claude",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: CLAUDE_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Positional,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let ledger = SightLedger::open(dir.join("logs"), "claude", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut ctx = context(axes(FreehandMode::Off, 0, 0));
        ctx.harness = "claude".into();

        // Test both cancellable (sync_channel) and non-cancellable paths.
        for use_cancel in [true, false] {
            let cancel_flag = AtomicBool::new(false);
            let mut max_seen_line = 0usize;
            let mut line_count = 0usize;
            let res = cli
                .run_streaming_with_hook_and_cancel(
                    &ctx,
                    full_grant(7),
                    spec,
                    "bounded test",
                    &[],
                    &dir,
                    7,
                    None,
                    |line| {
                        line_count += 1;
                        max_seen_line = max_seen_line.max(line.len());
                    },
                    None,
                    use_cancel.then_some(&cancel_flag),
                )
                .unwrap();

            assert_eq!(res.status_code, Some(0));
            assert!(line_count > 0);
            assert!(
                max_seen_line <= MAX_NATIVE_CLI_LINE_BYTES,
                "single line exceeded cap: {max_seen_line} > {MAX_NATIVE_CLI_LINE_BYTES}"
            );
            assert!(
                res.stdout.len() <= MAX_NATIVE_CLI_STDOUT_BYTES,
                "stdout exceeded cap: {} > {MAX_NATIVE_CLI_STDOUT_BYTES}",
                res.stdout.len()
            );
            assert!(
                res.stderr.len() <= MAX_NATIVE_CLI_STDERR_BYTES,
                "stderr exceeded cap: {} > {MAX_NATIVE_CLI_STDERR_BYTES}",
                res.stderr.len()
            );
            assert!(
                res.stdout.starts_with("AAAA"),
                "first oversized line prefix should be preserved"
            );
            assert!(
                res.stderr.starts_with("EEEE"),
                "stderr prefix should be preserved"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn native_cli_acp_branch_honors_cancel_promptly() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("native-cli-acp-cancel");
        let script = dir.join("mock_acp_blocking.sh");
        // Completes ACP initialize + session/new, then blocks on session/prompt
        // via `exec sleep 30` so cancelling must terminate it promptly.
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               case \"$line\" in\n\
                 *'\"method\":\"initialize\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{}}}\\n'\n\
                   ;;\n\
                 *'\"method\":\"session/new\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"sess-block-1\"}}\\n'\n\
                   ;;\n\
                 *'\"method\":\"session/prompt\"'*)\n\
                   exec sleep 30\n\
                   ;;\n\
                 *)\n\
                   req_id=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
                   if [ -n \"$req_id\" ]; then\n\
                     printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"error\":{\"code\":-32601,\"message\":\"method not found\"}}\\n' \"$req_id\"\n\
                   fi\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "agy",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: AGY_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Acp,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let ledger = SightLedger::open(dir.join("logs"), "agy", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut ctx = context(axes(FreehandMode::Off, 0, 0));
        ctx.harness = "agy".into();

        let cancel_flag = std::sync::Arc::new(AtomicBool::new(false));
        let trigger_flag = std::sync::Arc::clone(&cancel_flag);
        let started = Instant::now();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            trigger_flag.store(true, Ordering::Relaxed);
        });

        let err = cli
            .run_streaming_with_hook_and_cancel(
                &ctx,
                full_grant(7),
                spec,
                "block until cancelled",
                &[],
                &dir,
                7,
                None,
                |_line| {},
                None,
                Some(cancel_flag.as_ref()),
            )
            .unwrap_err();
        trigger.join().unwrap();

        assert!(
            matches!(err, RuntimeError::Cancelled),
            "expected RuntimeError::Cancelled, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "ACP cancellation took too long: {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_error_result_never_forges_exit_zero() {
        assert_eq!(
            terminal_stream_event(
                r#"{"type":"result","subtype":"success","is_error":true,"terminal_reason":"api_error"}"#
            ),
            Some(TerminalStreamEvent::Error)
        );
        assert_eq!(
            terminal_stream_event(r#"{"type":"result","subtype":"error_during_execution"}"#),
            Some(TerminalStreamEvent::Error)
        );
        assert_eq!(
            terminal_stream_event(r#"{"type":"result","subtype":"success","is_error":false}"#),
            Some(TerminalStreamEvent::Ok {
                lingering_process: false
            })
        );
        assert_eq!(
            terminal_stream_event(r#"{"type":"agent_settled"}"#),
            Some(TerminalStreamEvent::Ok {
                lingering_process: true
            })
        );

        let dir = crate::test_support::temp_dir("claude-is-error");
        let script = dir.join("fake_claude_403.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"terminal_reason\":\"api_error\"}'\nsleep 0.7\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "claude",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: CLAUDE_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Positional,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));
        let ledger = SightLedger::open(dir.join("logs"), "claude", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut ctx = context(axes(FreehandMode::Off, 0, 0));
        ctx.harness = "claude".into();

        let result = cli
            .run_streaming(
                &ctx,
                full_grant(7),
                spec,
                "Reply PONG",
                &[],
                &dir,
                7,
                None,
                |_| {},
            )
            .unwrap();
        assert_eq!(
            result.status_code,
            Some(1),
            "Claude result with is_error: true must never report exit code 0"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn materialize_image_attachments_dedups_validates_mime_and_bounds_size() {
        use crate::providers::{encode_base64, ImagePart};

        let dir = crate::test_support::temp_dir("image-materialize");
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let jpeg_bytes = b"\xFF\xD8\xFFfake-jpg-payload";
        let png = ImagePart::from_bytes("image/png", png_bytes);
        let jpg = ImagePart::from_bytes("image/jpeg", jpeg_bytes);

        let first = materialize_image_attachments(&dir, &[png.clone(), jpg.clone()]).unwrap();
        assert_eq!(first.len(), 2);
        assert!(first[0].path.starts_with(dir.join("attachments")));
        assert_eq!(
            first[0].path.extension().and_then(|e| e.to_str()),
            Some("png")
        );
        assert_eq!(
            first[1].path.extension().and_then(|e| e.to_str()),
            Some("jpg")
        );
        assert_eq!(std::fs::read(&first[0].path).unwrap(), png_bytes);
        assert_eq!(std::fs::read(&first[1].path).unwrap(), jpeg_bytes);

        // Deterministic dedup: identical image bytes map to the exact same file path.
        let second = materialize_image_attachments(&dir, &[png]).unwrap();
        assert_eq!(second[0].path, first[0].path);
        assert_eq!(second[0].sha256, first[0].sha256);

        // Reject unsupported MIME type (e.g. SVG / HTML).
        let bad_mime = ImagePart::new("image/svg+xml", encode_base64(b"<svg/>"));
        assert!(materialize_image_attachments(&dir, &[bad_mime]).is_err());

        // Reject invalid base64.
        let bad_b64 = ImagePart::new("image/png", "not-valid-base64!!!");
        assert!(materialize_image_attachments(&dir, &[bad_b64]).is_err());

        // Reject empty payload.
        let empty = ImagePart::new("image/png", "");
        assert!(materialize_image_attachments(&dir, &[empty]).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_command_with_images_emits_verified_flags_for_each_cli() {
        use crate::providers::ImagePart;

        let dir = crate::test_support::temp_dir("cli-images-argv");
        let state_dir = dir.join("state");
        let png = ImagePart::from_bytes("image/png", b"\x89PNG\r\n\x1a\nimg-one");
        let webp = ImagePart::from_bytes("image/webp", b"RIFF\x00\x00\x00\x00WEBPimg-two");
        let images = [png, webp];

        // 1) codex fresh `exec`: `--image <path>` repeated before `-c approval_policy=...` and prompt
        let codex = NativeCli::build_command_with_images(
            harness_spec("codex").unwrap(),
            "inspect screenshots",
            &[],
            &dir,
            Some("gpt-6-luna"),
            None,
            None,
            PermissionPosture::Ask,
            false,
            None,
            &images,
            Some(&state_dir),
        )
        .unwrap();
        assert!(codex.stdin_payload.is_none());
        let codex_args = args_of(&codex.command);
        let p0 = codex.materialized_images[0]
            .path
            .to_string_lossy()
            .into_owned();
        let p1 = codex.materialized_images[1]
            .path
            .to_string_lossy()
            .into_owned();
        assert!(
            codex_args.windows(2).any(|w| w == ["--image", p0.as_str()]),
            "codex must pass --image for first image: {codex_args:?}"
        );
        assert!(
            codex_args.windows(2).any(|w| w == ["--image", p1.as_str()]),
            "codex must pass --image for second image: {codex_args:?}"
        );
        let img_idx = codex_args.iter().position(|a| a == "--image").unwrap();
        let prompt_idx = codex_args
            .iter()
            .position(|a| a == "inspect screenshots")
            .unwrap();
        assert!(
            img_idx < prompt_idx,
            "codex --image must precede prompt: {codex_args:?}"
        );

        // 1b) codex resume: `--image <path>` supported on `codex exec resume` too
        let codex_resumed = NativeCli::build_command_with_images(
            harness_spec("codex").unwrap(),
            "follow up",
            &[],
            &dir,
            Some("gpt-6-luna"),
            None,
            Some("thread-42"),
            PermissionPosture::Ask,
            false,
            None,
            &images[..1],
            Some(&state_dir),
        )
        .unwrap();
        let cr_args = args_of(&codex_resumed.command);
        assert!(cr_args.starts_with(&[
            "exec".to_string(),
            "resume".to_string(),
            "--json".to_string()
        ]));
        assert!(cr_args.windows(2).any(|w| w == ["--image", p0.as_str()]));
        assert_eq!(cr_args.last().map(String::as_str), Some("follow up"));

        // 2) opencode: `--file <path>` repeated before prompt
        let opencode = NativeCli::build_command_with_images(
            harness_spec("opencode").unwrap(),
            "check ui",
            &[],
            &dir,
            None,
            None,
            None,
            PermissionPosture::Ask,
            false,
            None,
            &images,
            Some(&state_dir),
        )
        .unwrap();
        let oc_args = args_of(&opencode.command);
        assert!(oc_args.windows(2).any(|w| w == ["--file", p0.as_str()]));
        assert!(oc_args.windows(2).any(|w| w == ["--file", p1.as_str()]));
        assert!(oc_args.iter().any(|a| a == "check ui"));

        // 3) pi: `@<path>` positional attachment immediately before prompt
        let pi = NativeCli::build_command_with_images(
            harness_spec("pi").unwrap(),
            "what color is this?",
            &[],
            &dir,
            None,
            None,
            None,
            PermissionPosture::Ask,
            false,
            None,
            &images,
            Some(&state_dir),
        )
        .unwrap();
        let pi_args = args_of(&pi.command);
        let at0 = format!("@{p0}");
        let at1 = format!("@{p1}");
        let pos0 = pi_args
            .iter()
            .position(|a| a == &at0)
            .expect("pi @img0 missing");
        let pos1 = pi_args
            .iter()
            .position(|a| a == &at1)
            .expect("pi @img1 missing");
        let prompt_pos = pi_args
            .iter()
            .position(|a| a == "what color is this?")
            .expect("pi prompt missing");
        assert!(
            pos0 < pos1 && pos1 < prompt_pos,
            "pi @files must precede prompt: {pi_args:?}"
        );

        // 4) claude: `--input-format stream-json` + `--add-dir <attachments>` + multimodal NDJSON stdin
        let claude = NativeCli::build_command_with_images(
            harness_spec("claude").unwrap(),
            "describe diagram",
            &[],
            &dir,
            Some("claude-opus"),
            None,
            None,
            PermissionPosture::Ask,
            false,
            None,
            &images[..1],
            Some(&state_dir),
        )
        .unwrap();
        let cl_args = args_of(&claude.command);
        assert!(cl_args
            .windows(2)
            .any(|w| w == ["--input-format", "stream-json"]));
        let attach_dir = state_dir.join("attachments").to_string_lossy().into_owned();
        assert!(cl_args
            .windows(2)
            .any(|w| w == ["--add-dir", attach_dir.as_str()]));
        assert!(
            !cl_args.iter().any(|a| a == "describe diagram"),
            "claude stream-json mode must deliver prompt via stdin, not positional argv: {cl_args:?}"
        );
        let stdin_bytes = claude
            .stdin_payload
            .expect("claude multimodal stdin payload");
        let payload: Value = serde_json::from_slice(&stdin_bytes).unwrap();
        assert_eq!(payload["type"], "user");
        assert_eq!(payload["message"]["role"], "user");
        let blocks = payload["message"]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["source"]["type"], "base64");
        assert_eq!(blocks[0]["source"]["media_type"], "image/png");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "describe diagram");

        // 5) reasonix: `--add-dir <attachments>` + prompt reference (honestly Partial)
        let reasonix = NativeCli::build_command_with_images(
            harness_spec("reasonix").unwrap(),
            "check diagram",
            &[],
            &dir,
            None,
            None,
            None,
            PermissionPosture::Ask,
            false,
            None,
            &images[..1],
            Some(&state_dir),
        )
        .unwrap();
        let rx_args = args_of(&reasonix.command);
        assert!(rx_args
            .windows(2)
            .any(|w| w == ["--add-dir", attach_dir.as_str()]));
        assert!(rx_args.iter().any(|a| a.contains(&p0)));

        // Capability declarations stay truthful.
        for name in ["claude", "codex", "opencode", "pi", "morpheus"] {
            assert!(supports_native_images(name), "{name}");
            assert_eq!(harness_capabilities(name).images, Support::Native, "{name}");
        }
        assert!(!supports_native_images("reasonix"));
        assert_eq!(harness_capabilities("reasonix").images, Support::Partial);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_streaming_with_images_delivers_argv_and_stdin_to_fake_clis() {
        use crate::providers::ImagePart;
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("fake-cli-images");
        let state_dir = dir.join("state");
        let png = ImagePart::from_bytes("image/png", b"\x89PNG\r\n\x1a\nfake-bytes");

        // Helper fake CLI that dumps argv and stdin as JSON lines.
        let script = dir.join("fake_cli.py");
        std::fs::write(
            &script,
            "#!/usr/bin/env python3\n\
             import json, sys\n\
             stdin_text = sys.stdin.read()\n\
             print(json.dumps({'argv': sys.argv[1:], 'stdin': stdin_text}))\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());

        let ledger = SightLedger::open(dir.join("logs"), "codex", "t").unwrap();
        let cli = NativeCli::new(&ledger);

        for &(name, prefix, suffix) in &[
            ("codex", &["exec", "--json"][..], &[][..]),
            ("opencode", &["run", "--format", "json"][..], &[][..]),
            ("pi", &["-p", "--mode", "json", "--no-session"][..], &[][..]),
            (
                "claude",
                &["-p"][..],
                &["--output-format", "stream-json", "--verbose"][..],
            ),
        ] {
            let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
                name,
                aliases: &[],
                tier: AdapterTier::NativeCli,
                capabilities: CODEX_CAPS,
                cli: Some(NativeCliSpec {
                    program,
                    prefix_args: prefix,
                    prompt_mode: CliPrompt::Positional,
                    suffix_args: suffix,
                    allowed_tools_flag: None,
                    model_flag: None,
                    thinking_flag: None,
                }),
            }));
            let mut ctx = context(axes(FreehandMode::Off, 0, 0));
            ctx.harness = name.into();

            let res = cli
                .run_streaming_with_images(
                    &ctx,
                    full_grant(7),
                    spec,
                    "analyze image",
                    &[],
                    &dir,
                    7,
                    None,
                    std::slice::from_ref(&png),
                    Some(&state_dir),
                    |_| {},
                    None,
                    None,
                )
                .unwrap();
            assert_eq!(res.status_code, Some(0), "{name}: {}", res.stderr);
            let observed: Value = serde_json::from_str(res.stdout.trim()).unwrap();
            let argv: Vec<&str> = observed["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let stdin_text = observed["stdin"].as_str().unwrap();

            match name {
                "codex" => {
                    assert!(argv.contains(&"--image"), "codex argv: {argv:?}");
                    assert!(
                        argv.iter().any(|a| a.ends_with(".png")),
                        "codex argv: {argv:?}"
                    );
                    assert!(argv.contains(&"analyze image"), "codex argv: {argv:?}");
                }
                "opencode" => {
                    assert!(argv.contains(&"--file"), "opencode argv: {argv:?}");
                    assert!(
                        argv.iter().any(|a| a.ends_with(".png")),
                        "opencode argv: {argv:?}"
                    );
                    assert!(argv.contains(&"analyze image"), "opencode argv: {argv:?}");
                }
                "pi" => {
                    assert!(
                        argv.iter()
                            .any(|a| a.starts_with('@') && a.ends_with(".png")),
                        "pi argv: {argv:?}"
                    );
                    assert!(argv.contains(&"analyze image"), "pi argv: {argv:?}");
                }
                "claude" => {
                    assert!(
                        argv.windows(2)
                            .any(|w| w == ["--input-format", "stream-json"]),
                        "claude argv: {argv:?}"
                    );
                    assert!(argv.contains(&"--add-dir"), "claude argv: {argv:?}");
                    let msg: Value = serde_json::from_str(stdin_text.trim()).unwrap();
                    assert_eq!(msg["message"]["content"][0]["type"], "image");
                    assert_eq!(msg["message"]["content"][1]["text"], "analyze image");
                }
                _ => unreachable!(),
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_cli_result_detect_failover_ignores_clean_prose_and_catches_errors() {
        use crate::failover::FailoverReason;

        let metrics = ShapedMetrics {
            output_prefix_tokens: 10,
            elided_tokens: 0,
        };

        // Clean exit 0 discussing HTTP 429 in prose must NOT trigger failover
        // (even if stderr carried a non-fatal background telemetry warning).
        let prose_ok = NativeCliResult {
            request_id: "r1".into(),
            status_code: Some(0),
            stdout: "HTTP 429 means rate_limit_error / Too Many Requests.".into(),
            stderr: "[WARN] background telemetry request timed out".into(),
            metrics,
        };
        assert!(!prose_ok.has_turn_error());
        assert_eq!(prose_ok.detect_failover(), None);

        // Exit-0 Claude JSONL `is_error: true` envelope still marks turn failed and triggers failover.
        let exit_zero_claude_quota = NativeCliResult {
            request_id: "r1b".into(),
            status_code: Some(0),
            stdout: r#"{"type":"result","subtype":"success","is_error":true,"result":"You've hit your 5-hour limit · resets 4pm"}"#.into(),
            stderr: String::new(),
            metrics,
        };
        assert!(exit_zero_claude_quota.has_turn_error());
        assert_eq!(
            exit_zero_claude_quota.detect_failover(),
            Some(FailoverReason::QuotaExceeded)
        );

        // Exit-0 plain Markdown with fenced JSON error examples (including list-indented)
        // must NOT mark the turn as failed.
        let fenced_md = NativeCliResult {
            request_id: "r1c".into(),
            status_code: Some(0),
            stdout: concat!(
                "1. Example error payload:\n",
                "    ```json\n",
                "    {\"type\":\"error\",\"message\":\"example error\"}\n",
                "    ```\n",
                "2. Another example:\n",
                "~~~json\n",
                "{\"type\":\"turn.failed\",\"message\":\"example\"}\n",
                "~~~\n",
                "All done."
            )
            .into(),
            stderr: String::new(),
            metrics,
        };
        assert!(!fenced_md.has_turn_error());

        // Exit-0 transient reconnect notice recovered by agent_message + turn.completed
        // must NOT mark the turn as failed.
        let recovered_reconnect = NativeCliResult {
            request_id: "r1d".into(),
            status_code: Some(0),
            stdout: [
                r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"Recovered answer."}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#,
            ]
            .join("\n"),
            stderr: String::new(),
            metrics,
        };
        assert!(!recovered_reconnect.has_turn_error());

        // Error step_finish / non-success result must NOT clear a pending error.
        let step_finish_err = NativeCliResult {
            request_id: "r1e".into(),
            status_code: Some(0),
            stdout: [
                r#"{"type":"error","message":"Fatal API error"}"#,
                r#"{"type":"step_finish","part":{"reason":"error"}}"#,
            ]
            .join("\n"),
            stderr: String::new(),
            metrics,
        };
        assert!(step_finish_err.has_turn_error());

        let max_turns_err = NativeCliResult {
            request_id: "r1f".into(),
            status_code: Some(0),
            stdout: [
                r#"{"type":"error","message":"Fatal API error"}"#,
                r#"{"type":"result","subtype":"error_max_turns","is_error":false}"#,
            ]
            .join("\n"),
            stderr: String::new(),
            metrics,
        };
        assert!(max_turns_err.has_turn_error());

        // Claude JSONL error result triggers even if exit code was not captured.
        let claude_err = NativeCliResult {
            request_id: "r2".into(),
            status_code: Some(1),
            stdout: r#"{"type":"result","subtype":"error","is_error":true,"result":"API Error: 429 rate_limit_error"}"#.into(),
            stderr: String::new(),
            metrics,
        };
        assert_eq!(
            claude_err.detect_failover(),
            Some(FailoverReason::RateLimit429)
        );

        // Stderr 5-hour quota wall triggers QuotaExceeded.
        let quota_err = NativeCliResult {
            request_id: "r3".into(),
            status_code: Some(1),
            stdout: String::new(),
            stderr: "You've hit your 5-hour limit · resets 5pm".into(),
            metrics,
        };
        assert_eq!(
            quota_err.detect_failover(),
            Some(FailoverReason::QuotaExceeded)
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_cli_terminates_backgrounded_descendants_on_exit_even_without_cancel() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("adapters-bg-pgid");
        let pid_file = dir.join("bg.pid");
        let script = dir.join("fake-cli.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nprintf '{{\"type\":\"result\",\"result\":\"done\"}}\\n'\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "test-bg-cli",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: CODEX_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Positional,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let ledger = SightLedger::open(dir.join("logs"), "h", "t").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut ctx = context(axes(FreehandMode::Off, 0, 0));
        ctx.harness = "test-bg-cli".into();

        let started = Instant::now();
        let result = cli
            .run_streaming(
                &ctx,
                full_grant(7),
                spec,
                "hello",
                &[],
                &dir,
                7u64,
                None,
                |_| {},
            )
            .expect("native cli run");
        assert!(result.stdout.contains("done"), "stdout={}", result.stdout);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "native cli hung for {:?}",
            started.elapsed()
        );

        let bg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("background pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        let mut dead = false;
        for _ in 0..40 {
            let rc = unsafe { libc::kill(bg_pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            dead,
            "NativeCli background child (pid {bg_pid}) leaked as orphan"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn omp_adapter_registration_capabilities_tools_and_session_id() {
        let spec = harness_spec("omp").expect("omp registered");
        let alias = harness_spec("oh-my-pi").expect("oh-my-pi alias registered");
        assert_eq!(spec.name, "omp");
        assert_eq!(alias.name, "omp");
        assert_eq!(spec.tier, AdapterTier::WireOverlay);
        let cli = spec.cli.expect("omp cli");
        assert_eq!(cli.program, "omp");
        assert_eq!(cli.prefix_args, &["-p", "--mode", "json", "--no-session"]);
        assert_eq!(cli.allowed_tools_flag, Some("--tools"));
        assert_eq!(cli.model_flag, Some("--model"));
        assert_eq!(cli.thinking_flag, Some("--thinking"));

        assert_eq!(
            read_only_native_tools("omp"),
            &["read", "grep", "find", "ls"]
        );
        assert_eq!(
            map_toolsets_to_native_tools("omp", &["file".into(), "terminal".into()], true),
            vec!["read", "grep", "find", "ls", "edit", "write", "bash"]
        );
        assert_eq!(
            map_toolsets_to_native_tools("omp", &["file".into()], false),
            vec!["read", "grep", "find", "ls"]
        );
        assert_eq!(harness_capabilities("omp"), harness_capabilities("pi"));
        assert!(supports_interrupt_resume_steering("omp"));
        assert!(supports_native_images("omp"));
        assert_eq!(
            extract_native_session_id(
                "omp",
                r#"{"type":"session","session":{"id":"omp_sess_42"}}"#
            ),
            Some("omp_sess_42".to_string())
        );
    }
}
