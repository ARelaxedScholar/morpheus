//! BYOK provider connectors for the built-in loop.
//!
//! Two wire protocols cover every preset:
//!
//! * OpenAI-compatible Chat Completions (OpenAI, DeepSeek, OpenRouter, xAI,
//!   Groq, Together, Mistral, Ollama, vLLM, Gemini's OpenAI endpoint, and any
//!   explicit custom `base_url`).
//! * Anthropic Messages, with `x-api-key` / `anthropic-version` headers and a
//!   prompt-cache-friendly system block.
//!
//! [`ScriptedProvider`] replays deterministic responses so the whole loop can
//! be tested offline.
//!
//! API keys never enter the ledger or the request body. They are read from the
//! preset's environment variable at construction time.

use crate::error::{Result, RuntimeError};
use crate::http::{
    call_ureq, hardened_agent_config, read_response_string, response_header, send_json_ureq,
    HttpResponse, SafeUreqError,
};
use crate::tools::{ToolCall, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Who authored a conversation message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

/// One content block. Text, a model tool request, or a tool result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn tool_use(call: &ToolCall) -> Self {
        Self::ToolUse {
            id: call.id.clone(),
            name: call.name.clone(),
            input: call.input.clone(),
        }
    }

    pub fn tool_result(
        tool_use_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: content.into(),
            is_error,
        }
    }
}

/// One image attached to a conversation message.
///
/// `base64_data` is standard base64 image bytes without a data-URI prefix; the
/// wire encoders add the `data:<media_type>;base64,` framing themselves.
/// `handle` optionally carries the SHA-256 visual-anchor handle an evicted
/// image was stored under in the memory store, so a transcript can point back
/// to the bytes instead of re-uploading them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    /// e.g. `"image/png"`, `"image/jpeg"`, `"image/webp"`.
    pub media_type: String,
    /// Standard base64-encoded image bytes.
    pub base64_data: String,
    /// Optional SHA-256 visual-anchor handle (`"sha256:..."`).
    #[serde(default)]
    pub handle: Option<String>,
}

/// Maximum size (20 MiB) accepted when loading an image attachment from disk or clipboard.
pub const MAX_IMAGE_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

/// Standard RFC 4648 base64 encoder with `=` padding.
pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Standard RFC 4648 base64 decoder ignoring ASCII whitespace.
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let owned_clean;
    let clean: &[u8] = if input.bytes().any(|b| b.is_ascii_whitespace()) {
        owned_clean = input
            .bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .collect::<Vec<u8>>();
        &owned_clean
    } else {
        input.as_bytes()
    };
    if clean.is_empty() {
        return Some(Vec::new());
    }
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let (chunks, _) = clean.as_chunks::<4>();
    for (ci, chunk) in chunks.iter().enumerate() {
        let is_last = (ci + 1) * 4 == clean.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

/// Identify an image's MIME type from its magic header bytes.
pub fn detect_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Map an image MIME type to a canonical file extension.
pub fn image_extension_for_mime(media_type: &str) -> &'static str {
    match media_type.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

impl ImagePart {
    pub fn new(media_type: impl Into<String>, base64_data: impl Into<String>) -> Self {
        Self {
            media_type: media_type.into(),
            base64_data: base64_data.into(),
            handle: None,
        }
    }

    /// Encode raw image bytes into a base64 [`ImagePart`].
    pub fn from_bytes(media_type: impl Into<String>, bytes: &[u8]) -> Self {
        Self::new(media_type, encode_base64(bytes))
    }

    /// Attach a pre-bound `sha256:` receipt handle to this image part.
    pub fn with_handle(mut self, handle: impl Into<String>) -> Self {
        self.handle = Some(handle.into());
        self
    }

    /// Load an image file from disk, verify its magic header, and base64-encode it.
    pub fn from_path(path: &std::path::Path) -> Result<Self> {
        let meta = std::fs::metadata(path).map_err(|e| {
            RuntimeError::Adapter(format!("cannot read image {}: {e}", path.display()))
        })?;
        if meta.len() as usize > MAX_IMAGE_ATTACHMENT_BYTES {
            return Err(RuntimeError::Adapter(format!(
                "image {} is {} bytes (max {} bytes)",
                path.display(),
                meta.len(),
                MAX_IMAGE_ATTACHMENT_BYTES
            )));
        }
        let bytes = std::fs::read(path).map_err(|e| {
            RuntimeError::Adapter(format!("cannot read image {}: {e}", path.display()))
        })?;
        let media_type = detect_image_media_type(&bytes).ok_or_else(|| {
            RuntimeError::Adapter(format!(
                "unsupported or unrecognized image format: {}",
                path.display()
            ))
        })?;
        Ok(Self::from_bytes(media_type, &bytes))
    }
}

/// One append-only conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: MessageRole,
    pub content: Vec<ContentBlock>,
    /// Images attached to a user (or tool) turn. Empty for every existing
    /// constructor, and deserialized as empty for legacy transcripts.
    #[serde(default)]
    pub images: Vec<ImagePart>,
}

impl Message {
    pub fn new(role: MessageRole, content: Vec<ContentBlock>) -> Self {
        Self {
            role,
            content,
            images: Vec::new(),
        }
    }

    /// Attach images to this message.
    pub fn with_images(mut self, images: Vec<ImagePart>) -> Self {
        self.images = images;
        self
    }

    /// Append a text block, extending the trailing text block when there is
    /// one. Used for compact visual-anchor notes.
    pub fn append_text(&mut self, text: impl AsRef<str>) {
        let text = text.as_ref();
        if text.is_empty() {
            return;
        }
        match self.content.last_mut() {
            Some(ContentBlock::Text { text: existing }) => {
                if !existing.is_empty() {
                    existing.push('\n');
                }
                existing.push_str(text);
            }
            _ => self.content.push(ContentBlock::text(text)),
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(MessageRole::User, vec![ContentBlock::text(text)])
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self::new(MessageRole::Assistant, vec![ContentBlock::text(text)])
    }

    pub fn assistant_turn(text: impl Into<String>, calls: &[ToolCall]) -> Self {
        let mut content = Vec::new();
        let text = text.into();
        if !text.is_empty() {
            content.push(ContentBlock::text(text));
        }
        content.extend(calls.iter().map(ContentBlock::tool_use));
        Self::new(MessageRole::Assistant, content)
    }

    pub fn tool_results(results: &[(String, String, bool)]) -> Self {
        Self::new(
            MessageRole::Tool,
            results
                .iter()
                .map(|(id, content, is_error)| ContentBlock::tool_result(id, content, *is_error))
                .collect(),
        )
    }

    fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The exact, provider-neutral request the sight gate shaped.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderRequest {
    pub model: String,
    pub system: String,
    pub messages: std::sync::Arc<Vec<Message>>,
    pub tools: std::sync::Arc<Vec<ToolDefinition>>,
    pub max_tokens: u64,
    pub temperature: Option<f32>,
    /// Optional thinking/reasoning effort level for providers that accept one.
    pub thinking_effort: Option<String>,
}

/// The provider's answer for one turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderResponse {
    pub text: String,
    /// Accumulated reasoning/thinking text returned separately from visible
    /// assistant output (e.g. OpenAI `reasoning_content`/`reasoning` or
    /// Anthropic `thinking` blocks).
    #[serde(default)]
    pub thinking: String,
    pub tool_calls: Vec<ToolCall>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    pub stop_reason: Option<String>,
}

impl ProviderResponse {
    pub fn final_text(text: impl Into<String>, input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            text: text.into(),
            thinking: String::new(),
            tool_calls: Vec::new(),
            input_tokens,
            output_tokens,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            stop_reason: Some("stop".into()),
        }
    }

    pub fn tool_use(
        text: impl Into<String>,
        tool_calls: Vec<ToolCall>,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Self {
        Self {
            text: text.into(),
            thinking: String::new(),
            tool_calls,
            input_tokens,
            output_tokens,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            stop_reason: Some("tool_use".into()),
        }
    }
}

/// One live delta emitted during provider streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderStreamEvent<'a> {
    /// Visible assistant text delta.
    Text(&'a str),
    /// Reasoning/thinking delta kept separate from visible assistant text.
    Thinking(&'a str),
    /// Streamed tool-call name or JSON arguments fragment (used by TTSR).
    ToolCallDelta(&'a str),
}

/// A BYOK provider connector.
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn complete(&self, request: &ProviderRequest) -> Result<ProviderResponse>;

    /// Complete a turn while forwarding assistant text deltas. Providers that
    /// cannot stream fall back to a single non-streaming completion.
    fn complete_streaming(
        &self,
        request: &ProviderRequest,
        _on_delta: &mut dyn FnMut(&str),
    ) -> Result<ProviderResponse> {
        self.complete(request)
    }

    /// Complete a turn while forwarding assistant text deltas and checking an
    /// optional cooperative cancellation flag before sending and between
    /// streamed chunks.
    fn complete_streaming_cancellable(
        &self,
        request: &ProviderRequest,
        cancel: Option<&AtomicBool>,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ProviderResponse> {
        self.complete_streaming_until(request, &|| is_cancelled(cancel), on_delta)
    }

    /// Complete a turn while forwarding assistant text deltas and checking a
    /// cooperative stop predicate before sending and between streamed chunks.
    /// Returning `true` from `should_stop` aborts the stream immediately with
    /// [`RuntimeError::Cancelled`].
    fn complete_streaming_until(
        &self,
        request: &ProviderRequest,
        should_stop: &dyn Fn() -> bool,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ProviderResponse> {
        if should_stop() {
            return Err(RuntimeError::Cancelled);
        }
        self.complete_streaming(request, on_delta)
    }

    /// Complete a turn while forwarding both visible assistant text deltas and
    /// reasoning/thinking deltas, checking `should_stop` cooperatively.
    /// Defaults to [`Provider::complete_streaming_until`] so existing providers
    /// remain source-compatible.
    fn complete_streaming_events_until(
        &self,
        request: &ProviderRequest,
        should_stop: &dyn Fn() -> bool,
        on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
    ) -> Result<ProviderResponse> {
        self.complete_streaming_until(request, should_stop, &mut |delta| {
            on_event(ProviderStreamEvent::Text(delta));
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    OpenAiCompatible,
    Anthropic,
}

struct Preset {
    name: &'static str,
    aliases: &'static [&'static str],
    kind: ProviderKind,
    base_url: &'static str,
    api_key_env: &'static str,
}

const PRESETS: &[Preset] = &[
    Preset {
        name: "openai",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.openai.com/v1",
        api_key_env: "OPENAI_API_KEY",
    },
    Preset {
        name: "deepseek",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.deepseek.com/v1",
        api_key_env: "DEEPSEEK_API_KEY",
    },
    Preset {
        name: "openrouter",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://openrouter.ai/api/v1",
        api_key_env: "OPENROUTER_API_KEY",
    },
    Preset {
        name: "xai",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.x.ai/v1",
        api_key_env: "XAI_API_KEY",
    },
    Preset {
        name: "groq",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.groq.com/openai/v1",
        api_key_env: "GROQ_API_KEY",
    },
    Preset {
        name: "together",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.together.xyz/v1",
        api_key_env: "TOGETHER_API_KEY",
    },
    Preset {
        name: "mistral",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.mistral.ai/v1",
        api_key_env: "MISTRAL_API_KEY",
    },
    Preset {
        name: "ollama",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://localhost:11434/v1",
        api_key_env: "OLLAMA_API_KEY",
    },
    Preset {
        name: "lmstudio",
        aliases: &["lm-studio", "lm_studio"],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://localhost:1234/v1",
        api_key_env: "LMSTUDIO_API_KEY",
    },
    Preset {
        name: "vllm",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://localhost:8000/v1",
        api_key_env: "VLLM_API_KEY",
    },
    Preset {
        name: "llamacpp",
        aliases: &["llama.cpp", "llama-cpp", "llama-server"],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://localhost:8080/v1",
        api_key_env: "LLAMACPP_API_KEY",
    },
    Preset {
        name: "sglang",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://localhost:30000/v1",
        api_key_env: "SGLANG_API_KEY",
    },
    Preset {
        name: "mlx",
        aliases: &["mlx-lm", "mlx_lm"],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://localhost:8080/v1",
        api_key_env: "MLX_API_KEY",
    },
    Preset {
        name: "unsloth",
        aliases: &["unsloth-studio", "unsloth_studio"],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://localhost:8888/v1",
        api_key_env: "UNSLOTH_API_KEY",
    },
    Preset {
        name: "fireworks",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.fireworks.ai/inference/v1",
        api_key_env: "FIREWORKS_API_KEY",
    },
    Preset {
        name: "cerebras",
        aliases: &[],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://api.cerebras.ai/v1",
        api_key_env: "CEREBRAS_API_KEY",
    },
    Preset {
        name: "gemini-openai",
        aliases: &["gemini"],
        kind: ProviderKind::OpenAiCompatible,
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        api_key_env: "GEMINI_API_KEY",
    },
    Preset {
        name: "anthropic",
        aliases: &[],
        kind: ProviderKind::Anthropic,
        base_url: "https://api.anthropic.com/v1",
        api_key_env: "ANTHROPIC_API_KEY",
    },
];

/// A resolved provider route: protocol, base URL and the key variable to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key_env: String,
    /// True when the endpoint is local and therefore may run without a key.
    pub key_optional: bool,
}

impl ProviderConfig {
    /// Resolve a provider name (or an explicit custom base URL) into a config.
    /// Nothing is read from the key environment here; that is
    /// [`ProviderConfig::api_key`]'s job.
    pub fn resolve(name: &str, base_url_override: Option<&str>) -> Result<Self> {
        let requested = name.trim().to_ascii_lowercase();
        if requested.is_empty() {
            return Err(RuntimeError::Provider(
                "provider name must not be empty".into(),
            ));
        }
        let preset = PRESETS.iter().find(|preset| {
            preset.name == requested || preset.aliases.contains(&requested.as_str())
        });
        match preset {
            Some(preset) => {
                let default_url = match preset.name {
                    "ollama" => ollama_default_base_url(),
                    "unsloth" => unsloth_default_base_url(),
                    _ => preset.base_url.to_string(),
                };
                let base_url = base_url_override
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or(default_url)
                    .trim_end_matches('/')
                    .to_string();
                validate_base_url(&base_url)?;
                Ok(Self {
                    name: preset.name.to_string(),
                    kind: preset.kind,
                    key_optional: is_local_url(&base_url)
                        || matches!(
                            preset.name,
                            "ollama"
                                | "lmstudio"
                                | "vllm"
                                | "llamacpp"
                                | "sglang"
                                | "mlx"
                                | "unsloth"
                        ),
                    base_url,
                    api_key_env: preset.api_key_env.to_string(),
                })
            }
            None => {
                let base_url = base_url_override
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        RuntimeError::Provider(format!(
                            "unknown provider {name:?}; pass --provider custom --base-url <url> for an OpenAI-compatible endpoint"
                        ))
                    })?
                    .trim_end_matches('/')
                    .to_string();
                validate_base_url(&base_url)?;
                Ok(Self {
                    name: requested,
                    kind: ProviderKind::OpenAiCompatible,
                    key_optional: is_local_url(&base_url),
                    base_url,
                    api_key_env: "MORPHEUS_API_KEY".to_string(),
                })
            }
        }
    }

    /// Fallback environment variable names checked after `self.api_key_env`.
    fn fallback_api_key_envs(&self) -> &'static [&'static str] {
        if self.name == "unsloth" && self.api_key_env == "UNSLOTH_API_KEY" {
            &["UNSLOTH_STUDIO_AUTH_TOKEN"]
        } else {
            &[]
        }
    }

    /// True when a non-empty API key is configured for this provider in the
    /// environment or the local secret store (including preset fallback vars
    /// and numbered sibling keys `<ENV>_1`..`<ENV>_16`), using the same
    /// delimiter-splitting rules as [`Self::api_keys`].
    pub fn has_api_key(&self) -> bool {
        fn has_split_key(raw: &str) -> bool {
            raw.split([',', '\n', '\r'])
                .any(|part| !part.trim().is_empty())
        }

        let env_names: Vec<&str> = std::iter::once(self.api_key_env.as_str())
            .chain(self.fallback_api_key_envs().iter().copied())
            .filter(|env| !env.trim().is_empty())
            .collect();

        // Fast path: check process environment first to avoid disk I/O.
        for &env in &env_names {
            if std::env::var(env).is_ok_and(|value| has_split_key(&value)) {
                return true;
            }
            for idx in 1..=16usize {
                let numbered = format!("{env}_{idx}");
                if std::env::var(&numbered).is_ok_and(|value| has_split_key(&value)) {
                    return true;
                }
            }
        }

        let loaded = crate::secrets::SecretStore::load().unwrap_or_default();
        for &env in &env_names {
            if loaded.get(env).is_some_and(has_split_key) {
                return true;
            }
            for idx in 1..=16usize {
                let numbered = format!("{env}_{idx}");
                if loaded.get(&numbered).is_some_and(has_split_key) {
                    return true;
                }
            }
        }
        false
    }

    /// Read all configured API keys from the primary/fallback environment
    /// variables or local secret store, supporting comma/newline-separated
    /// values plus numbered sibling keys (`<ENV>_1`..`<ENV>_16`), deduplicated
    /// in discovery order.
    pub fn api_keys(&self) -> Result<Vec<String>> {
        fn push_split_keys(raw: &str, out: &mut Vec<String>, seen: &mut HashSet<String>) {
            for part in raw.split([',', '\n', '\r']) {
                let trimmed = part.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    out.push(trimmed.to_string());
                }
            }
        }

        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        let mut store: Option<crate::secrets::SecretStore> = None;

        for env in std::iter::once(self.api_key_env.as_str())
            .chain(self.fallback_api_key_envs().iter().copied())
        {
            if env.trim().is_empty() {
                continue;
            }
            if let Ok(value) = std::env::var(env) {
                push_split_keys(&value, &mut keys, &mut seen);
            }
            let loaded = store
                .get_or_insert_with(|| crate::secrets::SecretStore::load().unwrap_or_default());
            if let Some(value) = loaded.get(env) {
                push_split_keys(value, &mut keys, &mut seen);
            }
            for idx in 1..=16usize {
                let numbered = format!("{env}_{idx}");
                if let Ok(value) = std::env::var(&numbered) {
                    push_split_keys(&value, &mut keys, &mut seen);
                }
                if let Some(value) = loaded.get(&numbered) {
                    push_split_keys(value, &mut keys, &mut seen);
                }
            }
        }
        if !keys.is_empty() {
            return Ok(keys);
        }
        if self.key_optional {
            return Ok(vec![String::new()]);
        }
        Err(RuntimeError::Provider(format!(
            "provider {} needs an API key in {} (env or `morpheus secrets set {}`)",
            self.name, self.api_key_env, self.api_key_env
        )))
    }

    /// Read the primary API key from the environment, then the local secret
    /// store. A missing key is a clean error, never a silently empty
    /// Authorization header.
    pub fn api_key(&self) -> Result<String> {
        let keys = self.api_keys()?;
        Ok(keys.into_iter().next().unwrap_or_default())
    }

    pub fn endpoint(&self) -> String {
        match self.kind {
            ProviderKind::OpenAiCompatible => {
                format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
            }
            ProviderKind::Anthropic => {
                format!("{}/messages", self.base_url.trim_end_matches('/'))
            }
        }
    }
}

fn normalize_ollama_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    if with_scheme.ends_with("/v1") {
        Some(with_scheme)
    } else {
        Some(format!("{with_scheme}/v1"))
    }
}

fn ollama_default_base_url() -> String {
    std::env::var("OLLAMA_HOST")
        .ok()
        .as_deref()
        .and_then(normalize_ollama_host)
        .unwrap_or_else(|| "http://localhost:11434/v1".to_string())
}

fn map_bind_all_authority(authority: &str) -> Option<String> {
    if authority == "0.0.0.0" {
        return Some("127.0.0.1".to_string());
    }
    if let Some(rest) = authority.strip_prefix("0.0.0.0:") {
        return Some(format!("127.0.0.1:{rest}"));
    }
    if authority == "[::]" {
        return Some("127.0.0.1".to_string());
    }
    if let Some(rest) = authority.strip_prefix("[::]:") {
        return Some(format!("127.0.0.1:{rest}"));
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host = &after_open[..close];
        let after = &after_open[close + 1..];
        if host.is_empty() || (!after.is_empty() && !after.starts_with(':')) {
            return None;
        }
        return Some(authority.to_string());
    }
    // Bare IPv6 literal (e.g. `::`, `::1`, `fe80::1`): never misparse colons as a port.
    if let Ok(ip) = authority.parse::<std::net::Ipv6Addr>() {
        if ip.is_unspecified() {
            return Some("127.0.0.1".to_string());
        }
        return Some(format!("[{authority}]"));
    }
    Some(authority.to_string())
}

fn authority_has_port(authority: &str) -> bool {
    if authority.starts_with('[') {
        authority.contains("]:")
    } else {
        authority.contains(':')
    }
}

fn normalize_unsloth_host(raw: &str) -> Option<String> {
    if raw.chars().any(|ch| ch.is_control()) {
        return None;
    }
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(|ch| ch.is_whitespace()) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let (scheme, rest, explicit_scheme) = if lower.starts_with("http://") {
        ("http://", &trimmed["http://".len()..], true)
    } else if lower.starts_with("https://") {
        ("https://", &trimmed["https://".len()..], true)
    } else if trimmed.contains("://") {
        // Reject non-HTTP(S) schemes such as ftp://, ws://, file://, etc.
        return None;
    } else {
        ("http://", trimmed, false)
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let mut mapped_authority = map_bind_all_authority(authority)?;
    if !explicit_scheme && !authority_has_port(&mapped_authority) {
        mapped_authority.push_str(":8888");
    }
    let with_scheme = format!("{scheme}{mapped_authority}{path}");
    let final_url = if with_scheme.ends_with("/v1") {
        with_scheme
    } else {
        format!("{with_scheme}/v1")
    };
    validate_base_url(&final_url).ok()?;
    Some(final_url)
}

fn unsloth_default_base_url() -> String {
    std::env::var("UNSLOTH_BASE_URL")
        .ok()
        .as_deref()
        .and_then(normalize_unsloth_host)
        .or_else(|| {
            std::env::var("UNSLOTH_HOST")
                .ok()
                .as_deref()
                .and_then(normalize_unsloth_host)
        })
        .unwrap_or_else(|| "http://localhost:8888/v1".to_string())
}

/// A provider endpoint must be an explicit HTTP(S) URL: a bare host or an
/// `ftp://` typo should fail when the route is built, not on first request.
fn validate_base_url(base_url: &str) -> Result<()> {
    let lower = base_url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(RuntimeError::Provider(format!(
            "base URL must start with http:// or https://: {base_url:?}"
        )));
    }
    if base_url
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(RuntimeError::Provider(format!(
            "base URL contains whitespace or control characters: {base_url:?}"
        )));
    }
    Ok(())
}

pub(crate) fn is_local_url(url: &str) -> bool {
    let has_boundary = |prefix: &str| {
        url.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
    };
    has_boundary("http://localhost")
        || has_boundary("http://127.0.0.1")
        || has_boundary("http://0.0.0.0")
        || has_boundary("http://[::1]")
}

/// Build a live HTTP provider from a resolved config.
pub fn provider_for(config: &ProviderConfig) -> Result<Box<dyn Provider>> {
    Ok(Box::new(HttpProvider::new(config.clone())?))
}

/// Convenience: resolve a name/override, then build the provider.
pub fn provider_from_name(name: &str, base_url: Option<&str>) -> Result<Box<dyn Provider>> {
    let config = ProviderConfig::resolve(name, base_url)?;
    provider_for(&config)
}

/// Default number of automatic retries on transient HTTP/transport errors.
pub const DEFAULT_HTTP_MAX_RETRIES: usize = 3;
/// Initial exponential backoff delay before the first retry.
pub const DEFAULT_HTTP_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
/// Upper bound on any single retry delay (including `Retry-After` headers).
pub const MAX_HTTP_RETRY_DELAY: Duration = Duration::from_secs(30);

/// True for transient HTTP statuses worth retrying (408, 429, 5xx, Cloudflare/Anthropic 52x).
pub fn is_retryable_http_status(code: u16) -> bool {
    matches!(code, 408 | 429 | 500 | 502 | 503 | 504 | 520..=529)
}

fn is_retryable_transport_error(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            | ureq::Error::ConnectProxyFailed(_)
    )
}

fn is_retryable_io_kind(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    )
}

fn parse_retry_after_header(value: Option<&str>) -> Option<Duration> {
    let raw = value?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs).min(MAX_HTTP_RETRY_DELAY))
}

fn backoff_delay(base: Duration, retry_index: usize) -> Duration {
    let shift = retry_index.min(5) as u32;
    let multiplier = 1u32 << shift;
    base.saturating_mul(multiplier).min(MAX_HTTP_RETRY_DELAY)
}

/// Strip a trailing numeric key suffix (`_<digits>`) if present.
pub(crate) fn strip_numbered_key_suffix(key: &str) -> &str {
    if let Some((base, suffix)) = key.rsplit_once('_') {
        if !base.is_empty() && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            return base;
        }
    }
    key
}

/// True when `key` is one of Morpheus's own provider credential variables
/// (including numbered sibling keys `<ENV>_<digits>`).
/// Plugin and subprocess children have these removed so a repo-authored plugin
/// or shell command cannot read the operator's model API keys.
pub fn is_provider_secret_env(key: &str) -> bool {
    let base = strip_numbered_key_suffix(key);
    base == "MORPHEUS_API_KEY"
        || base == "UNSLOTH_STUDIO_AUTH_TOKEN"
        || PRESETS
            .iter()
            .any(|preset| !preset.api_key_env.is_empty() && preset.api_key_env == base)
}

struct KeySlot {
    key: String,
    cooldown_until: Option<Instant>,
}

struct ApiKeyPoolState {
    slots: Vec<KeySlot>,
    next_idx: usize,
}

/// Thread-safe multi-key cooldown pool for zero-sleep 429/529 rotation.
struct ApiKeyPool {
    all_keys: Vec<String>,
    state: Mutex<ApiKeyPoolState>,
}

impl ApiKeyPool {
    fn new(keys: Vec<String>) -> Self {
        let all_keys = if keys.is_empty() {
            vec![String::new()]
        } else {
            keys
        };
        let slots = all_keys
            .iter()
            .map(|k| KeySlot {
                key: k.clone(),
                cooldown_until: None,
            })
            .collect();
        Self {
            all_keys,
            state: Mutex::new(ApiKeyPoolState { slots, next_idx: 0 }),
        }
    }

    fn len(&self) -> usize {
        self.all_keys.len()
    }

    fn acquire(&self) -> (usize, String) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let len = state.slots.len();
        if len == 0 {
            return (0, String::new());
        }
        for slot in state.slots.iter_mut() {
            if slot.cooldown_until.is_some_and(|until| until <= now) {
                slot.cooldown_until = None;
            }
        }
        let start = state.next_idx % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            if state.slots[idx].cooldown_until.is_none() {
                return (idx, state.slots[idx].key.clone());
            }
        }
        // All keys are currently cooling down: pick the one expiring soonest.
        let mut best_idx = start;
        let mut best_until = state.slots[start].cooldown_until;
        for offset in 1..len {
            let idx = (start + offset) % len;
            if state.slots[idx].cooldown_until < best_until {
                best_idx = idx;
                best_until = state.slots[idx].cooldown_until;
            }
        }
        (best_idx, state.slots[best_idx].key.clone())
    }

    /// Place `idx` on cooldown (enforcing a non-zero floor so `Retry-After: 0`
    /// still rotates away from the rate-limited key) and return `true` if at
    /// least one other key is immediately healthy.
    fn mark_cooldown_and_has_healthy(&self, idx: usize, duration: Duration) -> bool {
        let now = Instant::now();
        let effective = duration.max(Duration::from_secs(1));
        let until = now.checked_add(effective).unwrap_or(now);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = state.slots.get_mut(idx) {
            slot.cooldown_until = Some(until);
        }
        if !state.slots.is_empty() {
            state.next_idx = (idx + 1) % state.slots.len();
        }
        state
            .slots
            .iter()
            .enumerate()
            .any(|(i, s)| i != idx && s.cooldown_until.is_none_or(|u| u <= now))
    }

    fn scrub(&self, text: &str) -> String {
        let mut out = text.to_string();
        for key in &self.all_keys {
            if !key.is_empty() {
                out = scrub_provider_secret(&out, key);
            }
        }
        out
    }
}

/// The ureq-backed live connector. Synchronous and tokio-free on purpose.
pub struct HttpProvider {
    config: ProviderConfig,
    key_pool: ApiKeyPool,
    agent: ureq::Agent,
    max_retries: usize,
    retry_base_delay: Duration,
}

/// Process-wide shared HTTP client with keep-alive TLS connection pooling.
///
/// Reusing a single `ureq::Agent` across turns, tabs, and in-process subagents
/// avoids paying a fresh DNS + TCP + TLS handshake (150-350 ms) on every model
/// call while staying 100% synchronous with zero async runtime overhead.
pub fn shared_http_agent() -> ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            hardened_agent_config()
                .timeout_connect(Some(Duration::from_secs(20)))
                .timeout_per_read(Some(Duration::from_secs(180)))
                .timeout_per_write(Some(Duration::from_secs(180)))
                .max_redirects(0)
                .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
                .max_idle_connections(32)
                .max_idle_connections_per_host(8)
                .build()
                .into()
        })
        .clone()
}

/// Extract `scheme://host[:port]` from an HTTP(S) provider base URL.
pub fn origin_from_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https://", rest)
    } else {
        let rest = trimmed.strip_prefix("http://")?;
        ("http://", rest)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    if authority.is_empty() || authority.contains(char::is_whitespace) || authority.contains('@') {
        return None;
    }
    Some(format!("{scheme}{authority}"))
}

/// Non-blocking background DNS + TLS pre-warm for a provider API origin.
///
/// Deduped per origin for the process lifetime (bounded to 64 origins) so
/// repeated TUI renders or switches never spam upstream endpoints. Any HTTP
/// response (including 404 or 405 on `HEAD /`) is fine: reading the empty HEAD
/// response returns the warm keep-alive TLS socket straight into
/// [`shared_http_agent`]'s idle pool.
pub fn prewarm_provider_origin(base_url: &str) {
    const MAX_PREWARMED_ORIGINS: usize = 64;
    let Some(origin) = origin_from_url(base_url) else {
        return;
    };
    static WARMED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warmed = WARMED.get_or_init(|| Mutex::new(HashSet::new()));
    {
        let mut guard = warmed.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_PREWARMED_ORIGINS || !guard.insert(origin.clone()) {
            return;
        }
    }
    let _ = std::thread::Builder::new()
        .name("morpheus-tls-prewarm".into())
        .spawn(move || {
            let _ = call_ureq(
                shared_http_agent()
                    .head(&origin)
                    .config()
                    .timeout_global(Some(Duration::from_secs(4)))
                    .build(),
            );
        });
}

/// Outcome of an opt-in, zero-token authenticated provider probe (`GET {base_url}/models`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthProbeOutcome {
    /// Endpoint accepted the credential (`2xx`) and optionally returned a model count.
    Authenticated {
        status: u16,
        model_count: Option<usize>,
    },
    /// Credential missing or rejected by the endpoint (`401` / `403`, or `status: 0` when no key is set).
    Unauthorized { status: u16, detail: String },
    /// Endpoint reached, but does not expose `/models` (`404` / `405` / `501`).
    Unsupported { status: u16, detail: String },
    /// Endpoint could not be reached, stalled, or returned a non-auth failure (`5xx` / transport error).
    Unreachable { detail: String },
}

const MAX_AUTH_PROBE_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_AUTH_PROBE_ERROR_BYTES: usize = 4 * 1024;
const MAX_PROVIDER_ERROR_BODY_BYTES: usize = 64 * 1024;

fn read_bounded_response_text(response: HttpResponse, max_bytes: usize) -> String {
    let mut bytes = Vec::new();
    let mut reader = response.into_body().into_reader().take(max_bytes as u64);
    let _ = reader.read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn read_bounded_error_body(response: HttpResponse, max_bytes: usize) -> String {
    let mut bytes = Vec::new();
    let mut reader = response.into_body().into_reader().take(max_bytes as u64);
    match reader.read_to_end(&mut bytes) {
        Ok(_) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) if !bytes.is_empty() => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => "(unreadable error body)".into(),
    }
}

/// Redact the configured API key (plus trimmed and JSON-escaped variants) from
/// any provider error text before truncation or surface in `RuntimeError::Provider`.
fn scrub_provider_secret(raw: &str, api_key: &str) -> String {
    if api_key.is_empty() || raw.is_empty() {
        return raw.to_string();
    }
    let mut cleaned = raw.replace(api_key, "[REDACTED]");
    let trimmed = api_key.trim();
    if !trimmed.is_empty() && trimmed != api_key {
        cleaned = cleaned.replace(trimmed, "[REDACTED]");
    }
    if let Ok(escaped) = serde_json::to_string(api_key) {
        let inner = escaped
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&escaped);
        if !inner.is_empty() && inner != api_key && inner != trimmed {
            cleaned = cleaned.replace(inner, "[REDACTED]");
        }
    }
    cleaned
}

fn scrub_probe_detail(raw: &str, api_key: &str) -> String {
    let cleaned = scrub_provider_secret(&raw.replace(['\r', '\n'], " "), api_key);
    let sanitized = crate::diagnostics::sanitize_text(&cleaned);
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate(&collapsed, 200)
}

fn extract_models_count(body: &str) -> Option<usize> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .map(Vec::len)
}

/// Perform a bounded, opt-in authenticated `GET {base_url}/models` probe against
/// a configured provider without consuming any model tokens.
///
/// Never calls `/chat/completions` or `/messages`, and strictly redacts any API
/// key value from every returned error or detail string.
pub fn probe_provider_auth(config: &ProviderConfig, timeout: Duration) -> AuthProbeOutcome {
    let api_key = match config.api_key() {
        Ok(key) => key,
        Err(_) => {
            return AuthProbeOutcome::Unauthorized {
                status: 0,
                detail: format!("missing API key in {}", config.api_key_env),
            };
        }
    };
    let timeout = timeout.max(Duration::from_millis(1));
    let agent: ureq::Agent = hardened_agent_config()
        .timeout_connect(Some(timeout))
        .timeout_per_read(Some(timeout))
        .timeout_per_write(Some(timeout))
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
        .build()
        .into();
    let url = format!("{}/models", config.base_url.trim_end_matches('/'));
    let mut request = agent.get(&url).header("accept", "application/json");
    match config.kind {
        ProviderKind::OpenAiCompatible => {
            if !api_key.is_empty() {
                request = request.header("authorization", &format!("Bearer {api_key}"));
            }
        }
        ProviderKind::Anthropic => {
            request = request
                .header("x-api-key", &api_key)
                .header("anthropic-version", "2023-06-01");
        }
    }
    match call_ureq(request) {
        Ok(response) => {
            let status = response.status().as_u16();
            if (300..400).contains(&status) {
                return AuthProbeOutcome::Unreachable {
                    detail: format!("HTTP {status}: redirects disabled"),
                };
            }
            if !(200..300).contains(&status) {
                return AuthProbeOutcome::Unreachable {
                    detail: format!("HTTP {status}"),
                };
            }
            let body = read_bounded_response_text(response, MAX_AUTH_PROBE_BODY_BYTES);
            let model_count = extract_models_count(&body);
            AuthProbeOutcome::Authenticated {
                status,
                model_count,
            }
        }
        Err(SafeUreqError::Status(code, response)) => {
            let raw = read_bounded_response_text(*response, MAX_AUTH_PROBE_ERROR_BYTES);
            let detail = scrub_probe_detail(&raw, &api_key);
            match code {
                401 | 403 => AuthProbeOutcome::Unauthorized {
                    status: code,
                    detail: if detail.is_empty() {
                        "authentication rejected".into()
                    } else {
                        detail
                    },
                },
                404 | 405 | 501 => AuthProbeOutcome::Unsupported {
                    status: code,
                    detail: if detail.is_empty() {
                        "endpoint does not expose /models".into()
                    } else {
                        detail
                    },
                },
                _ => AuthProbeOutcome::Unreachable {
                    detail: if detail.is_empty() {
                        format!("HTTP {code}")
                    } else {
                        format!("HTTP {code}: {detail}")
                    },
                },
            }
        }
        Err(SafeUreqError::Transport(transport)) => {
            let detail = scrub_probe_detail(
                &format_ureq_transport_error(&config.name, &transport),
                &api_key,
            );
            AuthProbeOutcome::Unreachable { detail }
        }
        Err(SafeUreqError::MalformedResponse(reason)) => AuthProbeOutcome::Unreachable {
            detail: scrub_probe_detail(&reason, &api_key),
        },
    }
}

fn format_transport_io_error(context: &str, err: &std::io::Error) -> String {
    if err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
        .is_some_and(|inner| matches!(inner, ureq::Error::Timeout(_)))
    {
        return format!(
            "{context}: transport stalled (timed out: {err}); retry or resume the turn"
        );
    }
    match err.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => format!(
            "{context}: transport stalled (timed out: {err}); retry or resume the turn"
        ),
        std::io::ErrorKind::UnexpectedEof
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::BrokenPipe => format!(
            "{context}: transport disconnected ({err}); check provider/network health and retry or resume the turn"
        ),
        _ => format!("{context}: {err}"),
    }
}

fn transport_source_io_kind(transport: &ureq::Error) -> Option<std::io::ErrorKind> {
    match transport {
        ureq::Error::Io(io_err) => Some(io_err.kind()),
        ureq::Error::Timeout(_) => Some(std::io::ErrorKind::TimedOut),
        _ => None,
    }
}

fn format_ureq_transport_error(provider: &str, transport: &ureq::Error) -> String {
    match transport_source_io_kind(transport) {
        Some(std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => format!(
            "{provider} transport stalled ({transport}); retry or resume the turn"
        ),
        Some(
            std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe,
        ) => format!(
            "{provider} transport disconnected ({transport}); check provider/network health and retry or resume the turn"
        ),
        _ if matches!(transport, ureq::Error::ConnectionFailed) => format!(
            "{provider} transport disconnected ({transport}); check provider/network health and retry or resume the turn"
        ),
        _ => format!("{provider} transport error: {transport}"),
    }
}

impl HttpProvider {
    pub fn new(config: ProviderConfig) -> Result<Self> {
        let keys = config.api_keys()?;
        let agent = shared_http_agent();
        Ok(Self {
            config,
            key_pool: ApiKeyPool::new(keys),
            agent,
            max_retries: DEFAULT_HTTP_MAX_RETRIES,
            retry_base_delay: DEFAULT_HTTP_RETRY_BASE_DELAY,
        })
    }

    /// Override retry count and base backoff delay (used by callers and tests).
    pub fn with_retry_policy(mut self, max_retries: usize, base_delay: Duration) -> Self {
        self.max_retries = max_retries;
        self.retry_base_delay = base_delay;
        self
    }

    fn scrub_error(&self, err: RuntimeError) -> RuntimeError {
        match err {
            RuntimeError::Provider(msg) => RuntimeError::Provider(self.key_pool.scrub(&msg)),
            other => other,
        }
    }

    fn post_json_once(
        &self,
        endpoint: &str,
        body: &Value,
        api_key: &str,
    ) -> std::result::Result<Value, HttpAttemptError> {
        let mut request = self
            .agent
            .post(endpoint)
            .header("content-type", "application/json");
        match self.config.kind {
            ProviderKind::OpenAiCompatible => {
                if !api_key.is_empty() {
                    request = request.header("authorization", &format!("Bearer {api_key}"));
                }
            }
            ProviderKind::Anthropic => {
                request = request
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01");
            }
        }
        match send_json_ureq(request, body) {
            Ok(response) => {
                let status = response.status().as_u16();
                if (300..400).contains(&status) {
                    return Err(HttpAttemptError {
                        retryable: false,
                        retry_after: None,
                        status_code: Some(status),
                        raw_detail: None,
                        message: self.key_pool.scrub(&format!(
                            "{} returned HTTP {status} redirect (redirects disabled)",
                            self.config.name
                        )),
                    });
                }
                if !(200..300).contains(&status) {
                    return Err(HttpAttemptError {
                        retryable: false,
                        retry_after: None,
                        status_code: Some(status),
                        raw_detail: None,
                        message: self.key_pool.scrub(&format!(
                            "{} returned unexpected HTTP {status}",
                            self.config.name
                        )),
                    });
                }
                let text = read_response_string(response).map_err(|err| match err {
                    ureq::Error::Io(io_err) => HttpAttemptError {
                        retryable: is_retryable_io_kind(io_err.kind()),
                        retry_after: None,
                        status_code: None,
                        raw_detail: None,
                        message: self.key_pool.scrub(&format_transport_io_error(
                            &format!("{} read response body", self.config.name),
                            &io_err,
                        )),
                    },
                    ureq::Error::Timeout(timeout) => HttpAttemptError {
                        retryable: true,
                        retry_after: None,
                        status_code: None,
                        raw_detail: None,
                        message: self.key_pool.scrub(&format!(
                            "{} read response body: transport stalled (timed out: {timeout}); retry or resume the turn",
                            self.config.name
                        )),
                    },
                    ureq::Error::Protocol(proto) => HttpAttemptError {
                        retryable: false,
                        retry_after: None,
                        status_code: None,
                        raw_detail: None,
                        message: self.key_pool.scrub(&format!(
                            "{}: malformed HTTP response ({proto})",
                            self.config.name
                        )),
                    },
                    other => HttpAttemptError {
                        retryable: false,
                        retry_after: None,
                        status_code: None,
                        raw_detail: None,
                        message: self.key_pool.scrub(&format!(
                            "{} read response body: {other}",
                            self.config.name
                        )),
                    },
                })?;
                serde_json::from_str::<Value>(&text).map_err(|err| HttpAttemptError {
                    retryable: err.is_eof(),
                    retry_after: None,
                    status_code: None,
                    raw_detail: None,
                    message: self
                        .key_pool
                        .scrub(&format!("{} decode response: {err}", self.config.name)),
                })
            }
            Err(SafeUreqError::Status(code, response)) => {
                let retry_after =
                    parse_retry_after_header(response_header(&response, "retry-after"));
                let raw_detail = read_bounded_error_body(*response, MAX_PROVIDER_ERROR_BODY_BYTES);
                let scrubbed_detail = self.key_pool.scrub(&raw_detail);
                Err(HttpAttemptError {
                    retryable: is_retryable_http_status(code),
                    retry_after,
                    status_code: Some(code),
                    raw_detail: Some(scrubbed_detail.clone()),
                    message: format!(
                        "{} returned HTTP {code}: {}",
                        self.config.name,
                        truncate(&scrubbed_detail, 800)
                    ),
                })
            }
            Err(SafeUreqError::Transport(transport)) => Err(HttpAttemptError {
                retryable: is_retryable_transport_error(&transport),
                retry_after: None,
                status_code: None,
                raw_detail: None,
                message: self
                    .key_pool
                    .scrub(&format_ureq_transport_error(&self.config.name, &transport)),
            }),
            Err(SafeUreqError::MalformedResponse(reason)) => Err(HttpAttemptError {
                retryable: false,
                retry_after: None,
                status_code: None,
                raw_detail: None,
                message: self
                    .key_pool
                    .scrub(&format!("{}: {reason}", self.config.name)),
            }),
        }
    }

    fn post_json(&self, body: &Value) -> Result<Value> {
        self.post_json_until(body, &|| false)
    }

    fn post_json_until(&self, body: &Value, should_stop: &dyn Fn() -> bool) -> Result<Value> {
        let endpoint = self.config.endpoint();
        let total_attempts = self.max_retries.saturating_add(1);
        let max_key_rotations = self.key_pool.len().saturating_sub(1);
        let mut current_body = body.clone();
        let mut stripped_extensions = false;
        let mut attempt = 0usize;
        let mut key_rotations = 0usize;
        while attempt < total_attempts {
            if should_stop() {
                return Err(RuntimeError::Cancelled);
            }
            let (key_idx, current_key) = self.key_pool.acquire();
            match self.post_json_once(&endpoint, &current_body, &current_key) {
                Ok(value) => return Ok(value),
                Err(err) => {
                    if self.config.kind == ProviderKind::OpenAiCompatible
                        && !stripped_extensions
                        && err.status_code.is_some_and(|code| {
                            is_unsupported_param_error(
                                code,
                                err.raw_detail.as_deref().unwrap_or_default(),
                            )
                        })
                        && strip_optional_openai_extensions(&mut current_body)
                    {
                        stripped_extensions = true;
                        continue;
                    }
                    if matches!(err.status_code, Some(429) | Some(529)) {
                        let cooldown = err.retry_after.unwrap_or(Duration::from_secs(60));
                        let has_healthy = self
                            .key_pool
                            .mark_cooldown_and_has_healthy(key_idx, cooldown);
                        if has_healthy && key_rotations < max_key_rotations {
                            key_rotations += 1;
                            continue;
                        }
                    }
                    if err.retryable && attempt + 1 < total_attempts {
                        let delay = err
                            .retry_after
                            .unwrap_or_else(|| backoff_delay(self.retry_base_delay, attempt));
                        if !delay.is_zero() && !sleep_until(delay, should_stop) {
                            return Err(RuntimeError::Cancelled);
                        }
                        attempt += 1;
                        continue;
                    }
                    let msg = if attempt > 0 {
                        format!("{} (after {} attempts)", err.message, attempt + 1)
                    } else {
                        err.message
                    };
                    return Err(RuntimeError::Provider(self.key_pool.scrub(&msg)));
                }
            }
        }
        Err(RuntimeError::Provider(format!(
            "{} request exhausted retries",
            self.config.name
        )))
    }
}

/// True when an OpenAI-compatible server rejected an optional request extension
/// (such as `stream_options` or `reasoning_effort`) with HTTP 400 or 422.
fn is_unsupported_param_error(code: u16, detail: &str) -> bool {
    if !matches!(code, 400 | 422) {
        return false;
    }
    let mentions_optional_extension = |text: &str| {
        text.contains("stream_options")
            || text.contains("include_usage")
            || text.contains("reasoning_effort")
    };
    let lower = detail.to_ascii_lowercase();
    if mentions_optional_extension(&lower) {
        return true;
    }
    let message_indicates_unknown_param = |msg_lower: &str| {
        let rejection = msg_lower.contains("unknown")
            || msg_lower.contains("unsupported")
            || msg_lower.contains("unrecognized")
            || msg_lower.contains("extra_forbidden")
            || msg_lower.contains("extra field")
            || msg_lower.contains("extra input")
            || msg_lower.contains("unexpected")
            || msg_lower.contains("not allowed")
            || msg_lower.contains("not permitted")
            || msg_lower.contains("additional properties");
        let target = msg_lower.contains("param")
            || msg_lower.contains("field")
            || msg_lower.contains("propert")
            || msg_lower.contains("argument")
            || msg_lower.contains("option");
        rejection && target
    };

    // Parse JSON error bodies structurally so the JSON key `"param"` in
    // standard OpenAI error payloads never triggers false-positive retries.
    if let Ok(json) = serde_json::from_str::<Value>(detail) {
        let error_obj = json.get("error").and_then(Value::as_object);
        let param = error_obj
            .and_then(|err| err.get("param"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = param {
            return mentions_optional_extension(&p.to_ascii_lowercase());
        }
        let message = error_obj
            .and_then(|err| err.get("message"))
            .and_then(Value::as_str)
            .or_else(|| json.get("message").and_then(Value::as_str))
            .or_else(|| json.get("detail").and_then(Value::as_str));
        return message
            .map(|msg| message_indicates_unknown_param(&msg.to_ascii_lowercase()))
            .unwrap_or(false);
    }

    message_indicates_unknown_param(&lower)
}

/// Remove optional OpenAI request extensions (`stream_options`, `reasoning_effort`).
/// Returns `true` if at least one field was removed.
fn strip_optional_openai_extensions(body: &mut Value) -> bool {
    let Some(map) = body.as_object_mut() else {
        return false;
    };
    let removed_stream_opts = map.remove("stream_options").is_some();
    let removed_reasoning = map.remove("reasoning_effort").is_some();
    removed_stream_opts || removed_reasoning
}

/// Sleep for `delay`, waking every 25ms to observe `should_stop`. Returns
/// `false` if stopped before the delay completed.
fn sleep_until(delay: Duration, should_stop: &dyn Fn() -> bool) -> bool {
    const SLICE: Duration = Duration::from_millis(25);
    let mut remaining = delay;
    while !remaining.is_zero() {
        if should_stop() {
            return false;
        }
        let step = remaining.min(SLICE);
        std::thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
    !should_stop()
}

struct HttpAttemptError {
    retryable: bool,
    retry_after: Option<Duration>,
    status_code: Option<u16>,
    raw_detail: Option<String>,
    message: String,
}

impl Provider for HttpProvider {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn complete(&self, request: &ProviderRequest) -> Result<ProviderResponse> {
        match self.config.kind {
            ProviderKind::OpenAiCompatible => {
                let body = openai_body(request);
                let value = self.post_json(&body)?;
                parse_openai_response_scrubbed(&value, "").map_err(|err| self.scrub_error(err))
            }
            ProviderKind::Anthropic => {
                let body = anthropic_body(request);
                let value = self.post_json(&body)?;
                parse_anthropic_response_scrubbed(&value, "").map_err(|err| self.scrub_error(err))
            }
        }
    }

    fn complete_streaming(
        &self,
        request: &ProviderRequest,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ProviderResponse> {
        self.complete_streaming_cancellable(request, None, on_delta)
    }

    fn complete_streaming_until(
        &self,
        request: &ProviderRequest,
        should_stop: &dyn Fn() -> bool,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ProviderResponse> {
        self.complete_streaming_events_until(request, should_stop, &mut |event| {
            if let ProviderStreamEvent::Text(delta) = event {
                on_delta(delta);
            }
        })
    }

    fn complete_streaming_events_until(
        &self,
        request: &ProviderRequest,
        should_stop: &dyn Fn() -> bool,
        on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
    ) -> Result<ProviderResponse> {
        if should_stop() {
            return Err(RuntimeError::Cancelled);
        }
        let endpoint = self.config.endpoint();
        let mut body = match self.config.kind {
            ProviderKind::OpenAiCompatible => {
                let mut body = openai_body(request);
                body["stream"] = Value::Bool(true);
                body["stream_options"] = json!({"include_usage": true});
                body
            }
            ProviderKind::Anthropic => {
                let mut body = anthropic_body(request);
                body["stream"] = Value::Bool(true);
                body
            }
        };
        let total_attempts = self.max_retries.saturating_add(1);
        let max_key_rotations = self.key_pool.len().saturating_sub(1);
        let mut attempt = 0usize;
        let mut key_rotations = 0usize;
        let mut stripped_extensions = false;
        let response = loop {
            if should_stop() {
                return Err(RuntimeError::Cancelled);
            }
            let (key_idx, current_key) = self.key_pool.acquire();
            let mut http = self
                .agent
                .post(&endpoint)
                .header("content-type", "application/json");
            match self.config.kind {
                ProviderKind::OpenAiCompatible => {
                    if !current_key.is_empty() {
                        http = http.header("authorization", &format!("Bearer {current_key}"));
                    }
                }
                ProviderKind::Anthropic => {
                    http = http
                        .header("x-api-key", &current_key)
                        .header("anthropic-version", "2023-06-01");
                }
            }
            match send_json_ureq(http, &body) {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if (300..400).contains(&status) {
                        return Err(RuntimeError::Provider(self.key_pool.scrub(&format!(
                            "{} returned HTTP {status} redirect (redirects disabled)",
                            self.config.name
                        ))));
                    }
                    if !(200..300).contains(&status) {
                        return Err(RuntimeError::Provider(self.key_pool.scrub(&format!(
                            "{} returned unexpected HTTP {status}",
                            self.config.name
                        ))));
                    }
                    break response;
                }
                Err(SafeUreqError::Status(code, response)) => {
                    let retry_after =
                        parse_retry_after_header(response_header(&response, "retry-after"));
                    let raw_detail =
                        read_bounded_error_body(*response, MAX_PROVIDER_ERROR_BODY_BYTES);
                    let detail = self.key_pool.scrub(&raw_detail);
                    if self.config.kind == ProviderKind::OpenAiCompatible
                        && !stripped_extensions
                        && is_unsupported_param_error(code, &detail)
                        && strip_optional_openai_extensions(&mut body)
                    {
                        stripped_extensions = true;
                        continue;
                    }
                    if matches!(code, 429 | 529) {
                        let cooldown = retry_after.unwrap_or(Duration::from_secs(60));
                        let has_healthy = self
                            .key_pool
                            .mark_cooldown_and_has_healthy(key_idx, cooldown);
                        if has_healthy && key_rotations < max_key_rotations {
                            key_rotations += 1;
                            continue;
                        }
                    }
                    if is_retryable_http_status(code) && attempt + 1 < total_attempts {
                        let delay = retry_after
                            .unwrap_or_else(|| backoff_delay(self.retry_base_delay, attempt));
                        if !delay.is_zero() && !sleep_until(delay, should_stop) {
                            return Err(RuntimeError::Cancelled);
                        }
                        attempt += 1;
                        continue;
                    }
                    let base_msg = format!(
                        "{} returned HTTP {code}: {}",
                        self.config.name,
                        truncate(&detail, 800)
                    );
                    let msg = if attempt > 0 {
                        format!("{base_msg} (after {} attempts)", attempt + 1)
                    } else {
                        base_msg
                    };
                    return Err(RuntimeError::Provider(self.key_pool.scrub(&msg)));
                }
                Err(SafeUreqError::MalformedResponse(reason)) => {
                    return Err(RuntimeError::Provider(
                        self.key_pool
                            .scrub(&format!("{}: {reason}", self.config.name)),
                    ));
                }
                Err(SafeUreqError::Transport(_transport)) => {
                    // A streaming request that never started is safe to retry as a
                    // normal completion unless the caller already stopped.
                    if should_stop() {
                        return Err(RuntimeError::Cancelled);
                    }
                    return match self.config.kind {
                        ProviderKind::OpenAiCompatible => {
                            let body = openai_body(request);
                            let value = self.post_json_until(&body, should_stop)?;
                            parse_openai_response_scrubbed(&value, "")
                                .map_err(|err| self.scrub_error(err))
                        }
                        ProviderKind::Anthropic => {
                            let body = anthropic_body(request);
                            let value = self.post_json_until(&body, should_stop)?;
                            parse_anthropic_response_scrubbed(&value, "")
                                .map_err(|err| self.scrub_error(err))
                        }
                    };
                }
            }
        };
        let reader = BufReader::new(response.into_body().into_reader());
        match self.config.kind {
            ProviderKind::OpenAiCompatible => {
                parse_openai_stream_events_until_scrubbed(reader, should_stop, "", on_event)
            }
            ProviderKind::Anthropic => {
                parse_anthropic_stream_events_until_scrubbed(reader, should_stop, "", on_event)
            }
        }
        .map_err(|err| self.scrub_error(err))
    }
}

/// Deterministic offline provider for tests. Replays scripted responses and
/// records every request it was given, so tests can prove no call happened.
pub struct ScriptedProvider {
    name: String,
    script: Mutex<VecDeque<ProviderResponse>>,
    requests: Mutex<Vec<ProviderRequest>>,
}

impl ScriptedProvider {
    pub fn new(name: impl Into<String>, script: Vec<ProviderResponse>) -> Self {
        Self {
            name: name.into(),
            script: Mutex::new(script.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// The requests observed so far, in order.
    pub fn requests(&self) -> Vec<ProviderRequest> {
        self.requests
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn call_count(&self) -> usize {
        self.requests.lock().map(|guard| guard.len()).unwrap_or(0)
    }

    pub fn remaining(&self) -> usize {
        self.script.lock().map(|guard| guard.len()).unwrap_or(0)
    }
}

impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn complete(&self, request: &ProviderRequest) -> Result<ProviderResponse> {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push(request.clone());
        }
        let mut script = self
            .script
            .lock()
            .map_err(|_| RuntimeError::Provider("scripted provider lock poisoned".into()))?;
        script
            .pop_front()
            .ok_or_else(|| RuntimeError::Provider("scripted provider has no response left".into()))
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible wire format
// ---------------------------------------------------------------------------

/// OpenAI-compatible `content`: a plain string when no images are attached,
/// otherwise a multimodal array of text and `image_url` parts.
fn openai_content(message: &Message) -> Value {
    if message.images.is_empty() {
        return Value::String(message.text());
    }
    let mut parts = Vec::new();
    let text = message.text();
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    parts.extend(message.images.iter().map(|image| {
        json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{};base64,{}", image.media_type, image.base64_data)
            }
        })
    }));
    Value::Array(parts)
}

fn openai_body(request: &ProviderRequest) -> Value {
    let mut messages = Vec::new();
    if !request.system.is_empty() {
        messages.push(json!({"role": "system", "content": request.system}));
    }
    for message in request.messages.iter() {
        match message.role {
            MessageRole::Assistant => {
                let text = message.text();
                let calls: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse { id, name, input } => Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": serde_json::to_string(input).unwrap_or_else(|_| "{}".into())
                            }
                        })),
                        _ => None,
                    })
                    .collect();
                if calls.is_empty() {
                    messages.push(json!({"role": "assistant", "content": text}));
                } else {
                    messages.push(json!({
                        "role": "assistant",
                        "content": if text.is_empty() { Value::Null } else { Value::String(text) },
                        "tool_calls": calls
                    }));
                }
            }
            MessageRole::Tool => {
                let extra_text = message.text();
                let mut pushed_tool_indices: Vec<usize> = Vec::new();
                for block in &message.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = block
                    {
                        let content = if *is_error {
                            format!("error: {content}")
                        } else {
                            content.clone()
                        };
                        pushed_tool_indices.push(messages.len());
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": tool_use_id,
                            "content": content
                        }));
                    }
                }
                if !message.images.is_empty() {
                    // The OpenAI `tool` role only carries a string, so images
                    // (and any accompanying text notes) ride along as a
                    // follow-up user turn.
                    messages.push(json!({"role": "user", "content": openai_content(message)}));
                } else if !extra_text.is_empty() {
                    // Preserve evicted visual-anchor notes attached to Tool
                    // messages instead of dropping ContentBlock::Text on the wire.
                    if let Some(&last_idx) = pushed_tool_indices.last() {
                        if let Some(existing) = messages[last_idx]
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                        {
                            let merged = if existing.is_empty() {
                                extra_text
                            } else {
                                format!("{existing}\n{extra_text}")
                            };
                            messages[last_idx]["content"] = Value::String(merged);
                        }
                    } else {
                        messages.push(json!({"role": "user", "content": extra_text}));
                    }
                }
            }
            MessageRole::System | MessageRole::User => {
                messages.push(json!({"role": "user", "content": openai_content(message)}));
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), Value::String(request.model.clone()));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), Value::Bool(false));
    body.insert("max_tokens".into(), Value::from(request.max_tokens));
    if !request.tools.is_empty() {
        body.insert(
            "tools".into(),
            Value::Array(
                request
                    .tools
                    .iter()
                    .map(ToolDefinition::to_openai)
                    .collect(),
            ),
        );
        body.insert("tool_choice".into(), Value::String("auto".into()));
    }
    if let Some(temperature) = request.temperature {
        body.insert("temperature".into(), Value::from(f64::from(temperature)));
    }
    if let Some(effort) = request
        .thinking_effort
        .as_deref()
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
    {
        body.insert("reasoning_effort".into(), Value::String(effort.to_string()));
    }
    Value::Object(body)
}

/// Iterate Server-Sent Events, calling `on_event(event_name, data)` for each
/// complete event. Handles multi-line `data:` fields and a trailing event,
/// aborting immediately with [`RuntimeError::Cancelled`] when `should_stop`
/// returns `true`.
fn read_sse_events_until<R: BufRead>(
    reader: R,
    should_stop: &dyn Fn() -> bool,
    mut on_event: impl FnMut(Option<&str>, &str) -> Result<bool>,
) -> Result<()> {
    let mut event_name: Option<String> = None;
    let mut data = String::new();
    for line in reader.lines() {
        if should_stop() {
            return Err(RuntimeError::Cancelled);
        }
        let line = line.map_err(|error| {
            RuntimeError::Provider(format_transport_io_error("read streaming response", &error))
        })?;
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data.is_empty() {
                if should_stop() {
                    return Err(RuntimeError::Cancelled);
                }
                let keep_going = on_event(event_name.take().as_deref(), &data)?;
                data.clear();
                if should_stop() {
                    return Err(RuntimeError::Cancelled);
                }
                if !keep_going {
                    return Ok(());
                }
            }
            event_name = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if should_stop() {
        return Err(RuntimeError::Cancelled);
    }
    if !data.is_empty() {
        let _ = on_event(event_name.as_deref(), &data)?;
    }
    Ok(())
}

fn tool_calls_from_stream(tools: BTreeMap<usize, (String, String, String)>) -> Vec<ToolCall> {
    tools
        .into_iter()
        .filter(|(_, (_, name, _))| !name.trim().is_empty())
        .map(|(index, (id, name, arguments))| {
            let id = if id.trim().is_empty() {
                format!("call_{index}")
            } else {
                id
            };
            let input = if arguments.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&arguments).unwrap_or(Value::Null)
            };
            ToolCall::new(id, name, input)
        })
        .collect()
}

#[cfg(test)]
fn parse_openai_stream<R: BufRead>(
    reader: R,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ProviderResponse> {
    parse_openai_stream_until(reader, &|| false, on_delta)
}

#[cfg(test)]
fn parse_openai_stream_cancellable<R: BufRead>(
    reader: R,
    cancel: Option<&AtomicBool>,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ProviderResponse> {
    parse_openai_stream_until(reader, &|| is_cancelled(cancel), on_delta)
}

fn openai_cache_read_tokens(usage: &Value) -> Option<u64> {
    usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
}

#[cfg(test)]
fn parse_openai_stream_until<R: BufRead>(
    reader: R,
    should_stop: &dyn Fn() -> bool,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ProviderResponse> {
    parse_openai_stream_events_until(reader, should_stop, &mut |event| {
        if let ProviderStreamEvent::Text(delta) = event {
            on_delta(delta);
        }
    })
}

#[cfg(test)]
fn parse_openai_stream_events_until<R: BufRead>(
    reader: R,
    should_stop: &dyn Fn() -> bool,
    on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
) -> Result<ProviderResponse> {
    parse_openai_stream_events_until_scrubbed(reader, should_stop, "", on_event)
}

const TOOL_CALL_DELTA_SWITCH_TAIL_BYTES: usize = 4096;

fn emit_tool_call_delta_for_slot(
    last_tool_call_index: &mut Option<usize>,
    index: usize,
    prior_tail: &str,
    delta: &str,
    on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
) {
    if delta.is_empty() {
        return;
    }
    let switched = last_tool_call_index.is_some_and(|prev| prev != index);
    *last_tool_call_index = Some(index);
    if switched {
        on_event(ProviderStreamEvent::ToolCallDelta("\n"));
        if !prior_tail.is_empty() {
            let tail = if prior_tail.len() > TOOL_CALL_DELTA_SWITCH_TAIL_BYTES {
                let mut start = prior_tail.len() - TOOL_CALL_DELTA_SWITCH_TAIL_BYTES;
                while start < prior_tail.len() && !prior_tail.is_char_boundary(start) {
                    start += 1;
                }
                &prior_tail[start..]
            } else {
                prior_tail
            };
            if !tail.is_empty() {
                on_event(ProviderStreamEvent::ToolCallDelta(tail));
            }
        }
    }
    on_event(ProviderStreamEvent::ToolCallDelta(delta));
}

fn parse_openai_stream_events_until_scrubbed<R: BufRead>(
    reader: R,
    should_stop: &dyn Fn() -> bool,
    secret: &str,
    on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
) -> Result<ProviderResponse> {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tools: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    let mut last_tool_call_index: Option<usize> = None;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cache_read_input_tokens = 0u64;
    let mut stop_reason = None;
    let mut done = false;

    read_sse_events_until(reader, should_stop, |_event, data| {
        let data = data.trim();
        if data.is_empty() {
            return Ok(true);
        }
        if data == "[DONE]" {
            done = true;
            return Ok(false);
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return Ok(true);
        };
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let scrubbed = scrub_provider_secret(&error.to_string(), secret);
            return Err(RuntimeError::Provider(format!(
                "streaming error: {}",
                truncate(&scrubbed, 600)
            )));
        }
        if let Some(usage) = value.get("usage") {
            input_tokens = usage
                .get("prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(input_tokens);
            output_tokens = usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(output_tokens);
            if let Some(cached) = openai_cache_read_tokens(usage) {
                cache_read_input_tokens = cached;
            }
        }
        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return Ok(true);
        };
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                if let Some(chunk) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(Value::as_str)
                {
                    if !chunk.is_empty() {
                        thinking.push_str(chunk);
                        on_event(ProviderStreamEvent::Thinking(chunk));
                    }
                }
                if let Some(chunk) = delta.get("content").and_then(Value::as_str) {
                    if !chunk.is_empty() {
                        text.push_str(chunk);
                        on_event(ProviderStreamEvent::Text(chunk));
                    }
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let raw_id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|id| !id.is_empty());
                        let raw_name = call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty());
                        let index = match call.get("index").and_then(Value::as_u64) {
                            Some(idx) => idx as usize,
                            None => {
                                if let Some(id) = raw_id {
                                    tools
                                        .iter()
                                        .find(|(_, (existing_id, _, _))| existing_id == id)
                                        .map(|(&idx, _)| idx)
                                        .unwrap_or_else(|| {
                                            tools.keys().next_back().map(|idx| idx + 1).unwrap_or(0)
                                        })
                                } else if raw_name.is_some() {
                                    tools.keys().next_back().map(|idx| idx + 1).unwrap_or(0)
                                } else {
                                    tools.keys().next_back().copied().unwrap_or(0)
                                }
                            }
                        };
                        let entry = tools.entry(index).or_default();
                        if let Some(id) = raw_id {
                            entry.0 = id.to_string();
                        }
                        if let Some(function) = call.get("function") {
                            if let Some(name) = raw_name {
                                emit_tool_call_delta_for_slot(
                                    &mut last_tool_call_index,
                                    index,
                                    &entry.2,
                                    name,
                                    on_event,
                                );
                                entry.1.push_str(name);
                            }
                            match function.get("arguments") {
                                Some(Value::String(arguments)) => {
                                    if !arguments.is_empty() {
                                        emit_tool_call_delta_for_slot(
                                            &mut last_tool_call_index,
                                            index,
                                            &entry.2,
                                            arguments,
                                            on_event,
                                        );
                                    }
                                    entry.2.push_str(arguments);
                                }
                                Some(Value::Null) | None => {}
                                Some(other) => {
                                    if let Ok(serialized) = serde_json::to_string(other) {
                                        if !serialized.is_empty() {
                                            emit_tool_call_delta_for_slot(
                                                &mut last_tool_call_index,
                                                index,
                                                &entry.2,
                                                &serialized,
                                                on_event,
                                            );
                                        }
                                        entry.2.push_str(&serialized);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                if !reason.is_empty() {
                    stop_reason = Some(reason.to_string());
                }
            }
        }
        Ok(true)
    })?;
    if !done && stop_reason.is_none() && text.is_empty() && thinking.is_empty() && tools.is_empty()
    {
        return Err(RuntimeError::Provider(
            "streaming response ended without content".into(),
        ));
    }
    Ok(ProviderResponse {
        text,
        thinking,
        tool_calls: tool_calls_from_stream(tools),
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens: 0,
        stop_reason,
    })
}

#[cfg(test)]
fn parse_anthropic_stream<R: BufRead>(
    reader: R,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ProviderResponse> {
    parse_anthropic_stream_until(reader, &|| false, on_delta)
}

#[cfg(test)]
fn parse_anthropic_stream_cancellable<R: BufRead>(
    reader: R,
    cancel: Option<&AtomicBool>,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ProviderResponse> {
    parse_anthropic_stream_until(reader, &|| is_cancelled(cancel), on_delta)
}

#[cfg(test)]
fn parse_anthropic_stream_until<R: BufRead>(
    reader: R,
    should_stop: &dyn Fn() -> bool,
    on_delta: &mut dyn FnMut(&str),
) -> Result<ProviderResponse> {
    parse_anthropic_stream_events_until(reader, should_stop, &mut |event| {
        if let ProviderStreamEvent::Text(delta) = event {
            on_delta(delta);
        }
    })
}

#[cfg(test)]
fn parse_anthropic_stream_events_until<R: BufRead>(
    reader: R,
    should_stop: &dyn Fn() -> bool,
    on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
) -> Result<ProviderResponse> {
    parse_anthropic_stream_events_until_scrubbed(reader, should_stop, "", on_event)
}

fn parse_anthropic_stream_events_until_scrubbed<R: BufRead>(
    reader: R,
    should_stop: &dyn Fn() -> bool,
    secret: &str,
    on_event: &mut dyn FnMut(ProviderStreamEvent<'_>),
) -> Result<ProviderResponse> {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tools: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    let mut last_tool_call_index: Option<usize> = None;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cache_read_input_tokens = 0u64;
    let mut cache_creation_input_tokens = 0u64;
    let mut stop_reason = None;

    read_sse_events_until(reader, should_stop, |event, data| {
        let data = data.trim();
        if data.is_empty() {
            return Ok(true);
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return Ok(true);
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event)
            .unwrap_or_default();
        match kind {
            "message_start" => {
                input_tokens = value
                    .pointer("/message/usage/input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(input_tokens);
                cache_read_input_tokens = value
                    .pointer("/message/usage/cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(cache_read_input_tokens);
                cache_creation_input_tokens = value
                    .pointer("/message/usage/cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(cache_creation_input_tokens);
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(block) = value.get("content_block") else {
                    return Ok(true);
                };
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        let entry = tools.entry(index).or_default();
                        if let Some(id) = block.get("id").and_then(Value::as_str) {
                            entry.0 = id.to_string();
                        }
                        if let Some(name) = block.get("name").and_then(Value::as_str) {
                            if !name.is_empty() {
                                emit_tool_call_delta_for_slot(
                                    &mut last_tool_call_index,
                                    index,
                                    &entry.2,
                                    name,
                                    on_event,
                                );
                            }
                            entry.1 = name.to_string();
                        }
                    }
                    Some("text") => {
                        if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                            if !chunk.is_empty() {
                                text.push_str(chunk);
                                on_event(ProviderStreamEvent::Text(chunk));
                            }
                        }
                    }
                    Some("thinking") => {
                        if let Some(chunk) = block.get("thinking").and_then(Value::as_str) {
                            if !chunk.is_empty() {
                                thinking.push_str(chunk);
                                on_event(ProviderStreamEvent::Thinking(chunk));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(delta) = value.get("delta") else {
                    return Ok(true);
                };
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(chunk) = delta.get("text").and_then(Value::as_str) {
                            if !chunk.is_empty() {
                                text.push_str(chunk);
                                on_event(ProviderStreamEvent::Text(chunk));
                            }
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(chunk) = delta.get("thinking").and_then(Value::as_str) {
                            if !chunk.is_empty() {
                                thinking.push_str(chunk);
                                on_event(ProviderStreamEvent::Thinking(chunk));
                            }
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            let entry = tools.entry(index).or_default();
                            if !partial.is_empty() {
                                emit_tool_call_delta_for_slot(
                                    &mut last_tool_call_index,
                                    index,
                                    &entry.2,
                                    partial,
                                    on_event,
                                );
                            }
                            entry.2.push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    stop_reason = Some(reason.to_string());
                }
                output_tokens = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(output_tokens);
                cache_read_input_tokens = value
                    .pointer("/usage/cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(cache_read_input_tokens);
                cache_creation_input_tokens = value
                    .pointer("/usage/cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(cache_creation_input_tokens);
            }
            "message_stop" => return Ok(false),
            "error" => {
                let scrubbed = scrub_provider_secret(data, secret);
                return Err(RuntimeError::Provider(format!(
                    "streaming error: {}",
                    truncate(&scrubbed, 400)
                )));
            }
            _ => {}
        }
        Ok(true)
    })?;
    Ok(ProviderResponse {
        text,
        thinking,
        tool_calls: tool_calls_from_stream(tools),
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
        stop_reason,
    })
}

#[cfg(test)]
fn parse_openai_response(value: &Value) -> Result<ProviderResponse> {
    parse_openai_response_scrubbed(value, "")
}

fn parse_openai_response_scrubbed(value: &Value, secret: &str) -> Result<ProviderResponse> {
    if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
        let scrubbed = scrub_provider_secret(&error.to_string(), secret);
        return Err(RuntimeError::Provider(format!(
            "provider error: {}",
            truncate(&scrubbed, 600)
        )));
    }
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| RuntimeError::Provider("response has no choices".into()))?;
    let message = choice.get("message").unwrap_or(&Value::Null);
    let text = match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut joined = String::new();
            for part in parts {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    if !joined.is_empty() {
                        joined.push('\n');
                    }
                    joined.push_str(t);
                }
            }
            joined
        }
        _ => String::new(),
    };
    let thinking = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, call) in calls.iter().enumerate() {
            let name = call
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .ok_or_else(|| RuntimeError::Provider("tool call has no name".into()))?;
            let input = match call
                .get("function")
                .and_then(|function| function.get("arguments"))
            {
                Some(Value::String(arguments)) => {
                    if arguments.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str::<Value>(arguments)
                            .unwrap_or_else(|_| Value::String(arguments.clone()))
                    }
                }
                Some(Value::Null) | None => json!({}),
                Some(other) => other.clone(),
            };
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{index}"));
            tool_calls.push(ToolCall::new(id, name, input));
        }
    }
    let input_tokens = value
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = value
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_input_tokens = value
        .get("usage")
        .and_then(openai_cache_read_tokens)
        .unwrap_or(0);
    let stop_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(ProviderResponse {
        text,
        thinking,
        tool_calls,
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens: 0,
        stop_reason,
    })
}

// ---------------------------------------------------------------------------
// Anthropic Messages wire format
// ---------------------------------------------------------------------------

/// One Anthropic base64 image content block.
fn anthropic_image_block(image: &ImagePart) -> Value {
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": image.media_type,
            "data": image.base64_data
        }
    })
}

/// Anthropic `content` for a user turn: text (when non-empty) plus the image
/// blocks attached to the message.
fn anthropic_content(message: &Message) -> Vec<Value> {
    let mut content = Vec::new();
    let text = message.text();
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    content.extend(message.images.iter().map(anthropic_image_block));
    content
}

pub(crate) fn anthropic_body(request: &ProviderRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();

    let flush_tools = |messages: &mut Vec<Value>, pending: &mut Vec<Value>| {
        if !pending.is_empty() {
            messages.push(json!({"role": "user", "content": std::mem::take(pending)}));
        }
    };

    for message in request.messages.iter() {
        match message.role {
            MessageRole::Tool => {
                let extra_text = message.text();
                let mut pushed_tool = false;
                for block in &message.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = block
                    {
                        pushed_tool = true;
                        pending_tool_results.push(json!({
                            "type": "tool_result",
                            "tool_use_id": tool_use_id,
                            "content": content,
                            "is_error": is_error
                        }));
                    }
                }
                if !message.images.is_empty() {
                    // Keep tool_result blocks and attached image/text blocks in
                    // the same user turn so we never emit two consecutive
                    // `"role": "user"` messages (which Anthropic rejects with HTTP 400).
                    pending_tool_results.extend(anthropic_content(message));
                } else if !extra_text.is_empty() {
                    // Preserve evicted visual-anchor notes attached to Tool
                    // messages instead of dropping ContentBlock::Text on the wire.
                    if pushed_tool {
                        if let Some(last) = pending_tool_results.last_mut() {
                            if let Some(existing) = last
                                .get("content")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                            {
                                let merged = if existing.is_empty() {
                                    extra_text
                                } else {
                                    format!("{existing}\n{extra_text}")
                                };
                                last["content"] = Value::String(merged);
                            }
                        }
                    } else {
                        flush_tools(&mut messages, &mut pending_tool_results);
                        messages.push(json!({
                            "role": "user",
                            "content": [{"type": "text", "text": extra_text}]
                        }));
                    }
                }
            }
            MessageRole::Assistant => {
                flush_tools(&mut messages, &mut pending_tool_results);
                let mut content = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text } if !text.is_empty() => {
                            content.push(json!({"type": "text", "text": text}));
                        }
                        ContentBlock::ToolUse { id, name, input } => {
                            content.push(json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": input
                            }));
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    messages.push(json!({"role": "assistant", "content": content}));
                }
            }
            MessageRole::System | MessageRole::User => {
                flush_tools(&mut messages, &mut pending_tool_results);
                let text = message.text();
                if !message.images.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": anthropic_content(message)
                    }));
                } else if !text.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": [{"type": "text", "text": text}]
                    }));
                }
            }
        }
    }
    flush_tools(&mut messages, &mut pending_tool_results);

    // Place a sliding prompt-cache breakpoint on the last content block of the
    // most recent message so multi-turn coding sessions hit Anthropic's KV
    // cache across turns (3 breakpoints total: last tool, system[0], last turn,
    // staying inside Anthropic's 4-breakpoint ceiling).
    if let Some(last_msg) = messages.last_mut() {
        if let Some(blocks) = last_msg.get_mut("content").and_then(Value::as_array_mut) {
            if let Some(last_block) = blocks.last_mut().and_then(Value::as_object_mut) {
                last_block.insert("cache_control".into(), json!({"type": "ephemeral"}));
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), Value::String(request.model.clone()));
    body.insert("max_tokens".into(), Value::from(request.max_tokens));
    if !request.system.is_empty() {
        // The system prompt is a cacheable prefix: stable text first, marked
        // ephemeral so Anthropic's prompt cache can reuse it across turns.
        body.insert(
            "system".into(),
            json!([{
                "type": "text",
                "text": request.system,
                "cache_control": {"type": "ephemeral"}
            }]),
        );
    }
    body.insert("messages".into(), Value::Array(messages));
    if !request.tools.is_empty() {
        let mut tool_defs: Vec<Value> = request
            .tools
            .iter()
            .map(ToolDefinition::to_anthropic)
            .collect();
        if let Some(last_tool) = tool_defs.last_mut().and_then(Value::as_object_mut) {
            last_tool.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }
        body.insert("tools".into(), Value::Array(tool_defs));
    }
    if let Some(temperature) = request.temperature {
        body.insert("temperature".into(), Value::from(f64::from(temperature)));
    }
    Value::Object(body)
}

#[cfg(test)]
fn parse_anthropic_response(value: &Value) -> Result<ProviderResponse> {
    parse_anthropic_response_scrubbed(value, "")
}

fn parse_anthropic_response_scrubbed(value: &Value, secret: &str) -> Result<ProviderResponse> {
    if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
        let scrubbed = scrub_provider_secret(&error.to_string(), secret);
        return Err(RuntimeError::Provider(format!(
            "provider error: {}",
            truncate(&scrubbed, 600)
        )));
    }
    let content = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| RuntimeError::Provider("response has no content blocks".into()))?;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    for (index, block) in content.iter().enumerate() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(chunk);
                }
            }
            Some("thinking") => {
                if let Some(chunk) = block.get("thinking").and_then(Value::as_str) {
                    if !thinking.is_empty() && !chunk.is_empty() {
                        thinking.push('\n');
                    }
                    thinking.push_str(chunk);
                }
            }
            Some("tool_use") => {
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RuntimeError::Provider("tool_use block has no name".into()))?;
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("toolu_{index}"));
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(ToolCall::new(id, name, input));
            }
            _ => {}
        }
    }
    let input_tokens = value
        .pointer("/usage/input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = value
        .pointer("/usage/output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_input_tokens = value
        .pointer("/usage/cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation_input_tokens = value
        .pointer("/usage/cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let stop_reason = value
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(ProviderResponse {
        text,
        thinking,
        tool_calls,
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
        stop_reason,
    })
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_none() {
        head
    } else {
        let mut out = head;
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn resolve_rejects_malformed_base_urls() {
        assert!(ProviderConfig::resolve("custom", Some("127.0.0.1:8888/v1")).is_err());
        assert!(ProviderConfig::resolve("custom", Some("ftp://example.com/v1")).is_err());
        assert!(ProviderConfig::resolve("openai", Some("http://x/v1 y")).is_err());
        let local = ProviderConfig::resolve("custom", Some("http://127.0.0.1:8888/v1")).unwrap();
        assert!(local.key_optional, "localhost needs no key");
    }

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "test-model".into(),
            system: "be exact".into(),
            messages: std::sync::Arc::new(vec![
                Message::user_text("hello"),
                Message::assistant_turn(
                    "",
                    &[ToolCall::new("c1", "read", json!({"path": "a.txt"}))],
                ),
                Message::tool_results(&[("c1".into(), "file body".into(), false)]),
            ]),
            tools: std::sync::Arc::new(vec![ToolDefinition::builtin(
                "read",
                "read a file",
                json!({"type": "object"}),
            )]),
            max_tokens: 512,
            temperature: Some(0.0),
            thinking_effort: None,
        }
    }

    #[test]
    fn presets_resolve_base_urls_and_key_env() {
        let openai = ProviderConfig::resolve("openai", None).unwrap();
        assert_eq!(openai.kind, ProviderKind::OpenAiCompatible);
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
        assert_eq!(openai.api_key_env, "OPENAI_API_KEY");

        let anthropic = ProviderConfig::resolve("anthropic", None).unwrap();
        assert_eq!(anthropic.kind, ProviderKind::Anthropic);
        assert_eq!(anthropic.api_key_env, "ANTHROPIC_API_KEY");

        let ollama = ProviderConfig::resolve("ollama", None).unwrap();
        assert!(ollama.key_optional);

        let custom = ProviderConfig::resolve("custom", Some("http://example.test/v1/")).unwrap();
        assert_eq!(custom.base_url, "http://example.test/v1");
        assert_eq!(custom.api_key_env, "MORPHEUS_API_KEY");

        assert!(ProviderConfig::resolve("telepathy", None).is_err());
        assert!(ProviderConfig::resolve("", None).is_err());
    }

    #[test]
    fn anthropic_protocol_uses_cache_friendly_system_blocks() {
        let body = anthropic_body(&request());
        assert_eq!(body["system"][0]["type"], json!("text"));
        assert_eq!(
            body["system"][0]["cache_control"]["type"],
            json!("ephemeral")
        );
        assert_eq!(body["tools"][0]["input_schema"]["type"], json!("object"));
        // Tool results arrive as user-side tool_result blocks.
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["content"][0]["type"], json!("tool_result"));
        assert_eq!(messages[1]["content"][0]["type"], json!("tool_use"));
    }

    #[test]
    fn openai_protocol_serializes_tool_calls() {
        let body = openai_body(&request());
        assert_eq!(body["tools"][0]["type"], json!("function"));
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], json!("system"));
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["name"],
            json!("read")
        );
        assert_eq!(messages[3]["role"], json!("tool"));
        assert_eq!(messages[3]["tool_call_id"], json!("c1"));
    }

    #[test]
    fn openai_protocol_serializes_images_as_multimodal_parts() {
        let mut req = request();
        Arc::make_mut(&mut req.messages)[0] = Message::user_text("what is in this screenshot?")
            .with_images(vec![ImagePart::new("image/png", "iVBORw0KGgo=")]);
        let body = openai_body(&req);
        let content = &body["messages"][1]["content"];
        assert_eq!(content[0]["type"], json!("text"));
        assert_eq!(content[0]["text"], json!("what is in this screenshot?"));
        assert_eq!(content[1]["type"], json!("image_url"));
        assert_eq!(
            content[1]["image_url"]["url"],
            json!("data:image/png;base64,iVBORw0KGgo=")
        );
    }

    #[test]
    fn openai_plain_text_regression_stays_a_string() {
        let body = openai_body(&request());
        let messages = body["messages"].as_array().unwrap();
        // No images: the user turn keeps the exact string content it always had.
        assert_eq!(messages[1]["content"], json!("hello"));
    }

    #[test]
    fn anthropic_protocol_serializes_images_as_base64_source_blocks() {
        let mut req = request();
        Arc::make_mut(&mut req.messages)[0] = Message::user_text("what is in this screenshot?")
            .with_images(vec![ImagePart::new("image/webp", "UklGRg==")]);
        let body = anthropic_body(&req);
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0]["type"], json!("text"));
        assert_eq!(content[0]["text"], json!("what is in this screenshot?"));
        assert_eq!(content[1]["type"], json!("image"));
        assert_eq!(content[1]["source"]["type"], json!("base64"));
        assert_eq!(content[1]["source"]["media_type"], json!("image/webp"));
        assert_eq!(content[1]["source"]["data"], json!("UklGRg=="));
    }

    #[test]
    fn anthropic_plain_text_regression_and_legacy_messages_deserialize() {
        let body = anthropic_body(&request());
        assert_eq!(
            body["messages"][0]["content"],
            json!([{"type": "text", "text": "hello"}])
        );

        // Transcripts written before images existed still load, with no images.
        let legacy: Message =
            serde_json::from_value(json!({"role": "user", "content": []})).unwrap();
        assert!(legacy.images.is_empty());
    }

    #[test]
    fn openai_protocol_passes_reasoning_effort_when_requested() {
        let mut req = request();
        req.thinking_effort = Some("high".into());
        assert_eq!(openai_body(&req)["reasoning_effort"], json!("high"));

        // An absent (or blank) effort leaves the wire payload untouched.
        assert!(openai_body(&request()).get("reasoning_effort").is_none());
        req.thinking_effort = Some("  ".into());
        assert!(openai_body(&req).get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_parse_for_both_protocols() {
        let openai = parse_openai_response(&json!({
            "choices": [{
                "message": {
                    "content": "checking",
                    "tool_calls": [{
                        "id": "call_9",
                        "function": {"name": "bash", "arguments": "{\"command\":\"ls\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        }))
        .unwrap();
        assert_eq!(openai.input_tokens, 11);
        assert_eq!(openai.output_tokens, 7);
        assert_eq!(openai.tool_calls[0].name, "bash");
        assert_eq!(openai.tool_calls[0].input["command"], json!("ls"));

        let anthropic = parse_anthropic_response(&json!({
            "content": [
                {"type": "text", "text": "done"},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "x"}}
            ],
            "usage": {"input_tokens": 3, "output_tokens": 4},
            "stop_reason": "tool_use"
        }))
        .unwrap();
        assert_eq!(anthropic.text, "done");
        assert_eq!(anthropic.tool_calls[0].name, "read");
        assert_eq!(anthropic.input_tokens, 3);
    }

    #[test]
    fn scripted_provider_replays_and_records() {
        let provider = ScriptedProvider::new(
            "scripted",
            vec![
                ProviderResponse::tool_use(
                    "",
                    vec![ToolCall::new("c1", "read", json!({"path": "a"}))],
                    4,
                    5,
                ),
                ProviderResponse::final_text("all done", 6, 7),
            ],
        );
        let first = provider.complete(&request()).unwrap();
        assert_eq!(first.tool_calls[0].name, "read");
        let second = provider.complete(&request()).unwrap();
        assert_eq!(second.text, "all done");
        assert_eq!(provider.call_count(), 2);
        assert_eq!(provider.remaining(), 0);
        assert!(provider.complete(&request()).is_err());
    }

    #[test]
    fn encode_base64_and_image_magic_detection_match_rfc_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

        assert_eq!(
            detect_image_media_type(b"\x89PNG\r\n\x1a\nxxxx"),
            Some("image/png")
        );
        assert_eq!(
            detect_image_media_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(detect_image_media_type(b"GIF89a..."), Some("image/gif"));
        assert_eq!(
            detect_image_media_type(b"RIFF\x00\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(detect_image_media_type(b"plain text"), None);

        let part = ImagePart::from_bytes("image/png", b"foo");
        assert_eq!(part.media_type, "image/png");
        assert_eq!(part.base64_data, "Zm9v");

        assert_eq!(decode_base64(""), Some(Vec::new()));
        assert_eq!(decode_base64("Zg=="), Some(b"f".to_vec()));
        assert_eq!(decode_base64("Zm8="), Some(b"fo".to_vec()));
        assert_eq!(decode_base64("Zm9v"), Some(b"foo".to_vec()));
        assert_eq!(decode_base64("Zm9vYmFy"), Some(b"foobar".to_vec()));
        assert_eq!(decode_base64("not-valid!"), None);
    }

    #[test]
    fn tool_message_evicted_image_anchor_text_survives_on_both_wires() {
        let mut tool_msg = Message::tool_results(&[("c1".into(), "crop ok".into(), false)]);
        tool_msg.append_text("[evicted image · image/png · handle sha256:abcd]");

        let mut req = request();
        req.messages = Arc::new(vec![
            Message::user_text("inspect"),
            Message::assistant_turn("", &[ToolCall::new("c1", "crop", json!({}))]),
            tool_msg,
        ]);

        let oa = openai_body(&req);
        let oa_tool = oa["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool")
            .unwrap();
        assert!(
            oa_tool["content"]
                .as_str()
                .unwrap()
                .contains("[evicted image · image/png · handle sha256:abcd]"),
            "OpenAI tool wire must retain evicted image anchor: {oa_tool}"
        );

        let an = anthropic_body(&req);
        let an_tool = &an["messages"][2]["content"][0];
        assert!(
            an_tool["content"]
                .as_str()
                .unwrap()
                .contains("[evicted image · image/png · handle sha256:abcd]"),
            "Anthropic tool_result wire must retain evicted image anchor: {an_tool}"
        );
    }

    #[test]
    fn anthropic_tool_message_with_images_never_emits_consecutive_user_roles() {
        let tool_msg = Message::tool_results(&[("c1".into(), "ok".into(), false)])
            .with_images(vec![ImagePart::new("image/png", "Zm9v")]);
        let mut req = request();
        req.messages = Arc::new(vec![
            Message::user_text("look"),
            Message::assistant_turn("", &[ToolCall::new("c1", "read_handle", json!({}))]),
            tool_msg,
        ]);
        let body = anthropic_body(&req);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "tool_result + image must merge into one user turn: {body}"
        );
        for pair in msgs.windows(2) {
            assert_ne!(
                pair[0]["role"], pair[1]["role"],
                "Anthropic rejects consecutive messages with the same role: {body}"
            );
        }
        let content = msgs[2]["content"].as_array().unwrap();
        assert!(content.iter().any(|b| b["type"] == "tool_result"));
        assert!(content.iter().any(|b| b["type"] == "image"));
    }

    #[test]
    fn provider_credentials_are_identified_for_plugin_scrubbing() {
        assert!(is_provider_secret_env("OPENAI_API_KEY"));
        assert!(is_provider_secret_env("ANTHROPIC_API_KEY"));
        assert!(!is_provider_secret_env("TAVILY_API_KEY"));
        assert!(!is_provider_secret_env("PATH"));
    }

    #[test]
    fn openai_sse_stream_accumulates_text_tools_and_usage() {
        let events = [
            json!({"choices":[{"delta":{"content":"Hel"}}]}),
            json!({"choices":[{"delta":{"content":"lo"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"note.txt\"}"}}]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":7}}),
        ];
        let mut raw = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        raw.push_str("data: [DONE]\n\n");

        let mut deltas = String::new();
        let response = parse_openai_stream(std::io::Cursor::new(raw.as_bytes()), &mut |delta| {
            deltas.push_str(delta)
        })
        .unwrap();
        assert_eq!(deltas, "Hello");
        assert_eq!(response.text, "Hello");
        assert_eq!(response.input_tokens, 12);
        assert_eq!(response.output_tokens, 7);
        assert_eq!(response.stop_reason.as_deref(), Some("tool_calls"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "read");
        assert_eq!(response.tool_calls[0].input["path"], "note.txt");
    }

    #[test]
    fn anthropic_sse_stream_accumulates_text_and_tool_input() {
        let events = [
            (
                "message_start",
                json!({"type":"message_start","message":{"usage":{"input_tokens":21}}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Hi "}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"there"}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"x.txt\"}"}}),
            ),
            (
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ];
        let raw = events
            .iter()
            .map(|(name, event)| format!("event: {name}\ndata: {event}\n\n"))
            .collect::<String>();

        let mut deltas = String::new();
        let response = parse_anthropic_stream(std::io::Cursor::new(raw.as_bytes()), &mut |delta| {
            deltas.push_str(delta)
        })
        .unwrap();
        assert_eq!(deltas, "Hi there");
        assert_eq!(response.text, "Hi there");
        assert_eq!(response.input_tokens, 21);
        assert_eq!(response.output_tokens, 9);
        assert_eq!(response.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].input["path"], "x.txt");
    }

    fn spawn_mock_http_server(
        responses: Vec<Vec<u8>>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);

        let handle = std::thread::spawn(move || {
            for raw_response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                if !raw_response.is_empty() {
                    let _ = stream.write_all(&raw_response);
                    let _ = stream.flush();
                }
                drop(stream);
            }
        });

        (format!("http://{addr}/v1"), hits, handle)
    }

    fn ok_openai_http_response(text: &str) -> Vec<u8> {
        let body = json!({
            "choices": [{
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
        .to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    fn local_http_provider(base_url: String) -> HttpProvider {
        let config = ProviderConfig {
            name: "test-local".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url,
            api_key_env: String::new(),
            key_optional: true,
        };
        HttpProvider::new(config)
            .unwrap()
            .with_retry_policy(3, Duration::from_millis(1))
    }

    #[test]
    fn http_provider_retries_eof_and_transient_status_until_success() {
        use std::sync::atomic::Ordering;

        // 1) Abrupt EOF (empty response -> closed socket)
        // 2) Truncated JSON body (mid-stream EOF)
        // 3) HTTP 503 Service Unavailable
        // 4) HTTP 200 OK
        let truncated_body = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[".to_vec();
        let err_503 = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 10\r\nConnection: close\r\n\r\noverloaded".to_vec();
        let (base_url, hits, handle) = spawn_mock_http_server(vec![
            Vec::new(),
            truncated_body,
            err_503,
            ok_openai_http_response("recovered after retries"),
        ]);

        let provider = local_http_provider(base_url);
        let resp = provider.complete(&request()).unwrap();
        assert_eq!(resp.text, "recovered after retries");
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        let _ = handle.join();
    }

    #[test]
    fn http_provider_retries_429_and_does_not_retry_400() {
        use std::sync::atomic::Ordering;

        let err_429 = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait".to_vec();
        let (base_url, hits, handle) =
            spawn_mock_http_server(vec![err_429, ok_openai_http_response("ok after 429")]);
        let provider = local_http_provider(base_url);
        let resp = provider.complete(&request()).unwrap();
        assert_eq!(resp.text, "ok after 429");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let _ = handle.join();

        let err_400 = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad payload".to_vec();
        let (base_url, hits, handle) = spawn_mock_http_server(vec![err_400]);
        let provider = local_http_provider(base_url);
        let err = provider.complete(&request()).unwrap_err();
        assert!(err.to_string().contains("HTTP 400"));
        assert!(!err.to_string().contains("after"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "HTTP 400 must not be retried"
        );
        let _ = handle.join();
    }

    #[test]
    fn http_provider_reports_attempt_count_when_retries_exhausted() {
        use std::sync::atomic::Ordering;

        let err_502 = || {
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 7\r\nConnection: close\r\n\r\ngateway"
                .to_vec()
        };
        let (base_url, hits, handle) =
            spawn_mock_http_server(vec![err_502(), err_502(), err_502(), err_502()]);
        let provider = local_http_provider(base_url);
        let err = provider.complete(&request()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("HTTP 502"), "unexpected error: {msg}");
        assert!(msg.contains("4 attempts"), "unexpected error: {msg}");
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        let _ = handle.join();
    }

    #[test]
    fn origin_extraction_and_prewarm_dedup_once() {
        use std::sync::atomic::Ordering;

        assert_eq!(
            origin_from_url("https://api.anthropic.com/v1/messages").as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(
            origin_from_url("http://127.0.0.1:11434/v1?foo=bar").as_deref(),
            Some("http://127.0.0.1:11434")
        );
        assert_eq!(origin_from_url("ftp://example.com"), None);
        assert_eq!(origin_from_url("not a url"), None);

        let head_ok = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (base_url, hits, handle) = spawn_mock_http_server(vec![head_ok]);
        prewarm_provider_origin(&format!("{base_url}/v1/chat/completions"));
        // Second call to same origin with a different path must be deduped.
        prewarm_provider_origin(&format!("{base_url}/v1/models"));
        let _ = handle.join();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn anthropic_body_sets_three_ephemeral_cache_breakpoints() {
        let mut req = request();
        req.tools = Arc::new(vec![
            ToolDefinition::builtin("read", "read a file", json!({"type": "object"})),
            ToolDefinition::builtin("edit", "edit a file", json!({"type": "object"})),
        ]);
        let body = anthropic_body(&req);
        // 1) Last tool only.
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body["tools"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // 2) system[0].
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // 3) Last content block of last message only.
        let messages = body["messages"].as_array().unwrap();
        assert!(messages[0]["content"][0].get("cache_control").is_none());
        assert!(messages[1]["content"][0].get("cache_control").is_none());
        assert_eq!(
            messages[2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn streaming_sse_aborts_immediately_when_cancelled() {
        let cancel = AtomicBool::new(false);
        let openai_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut seen = Vec::new();
        let err = parse_openai_stream_cancellable(
            std::io::Cursor::new(openai_sse),
            Some(&cancel),
            &mut |chunk| {
                seen.push(chunk.to_string());
                cancel.store(true, Ordering::SeqCst);
            },
        )
        .unwrap_err();
        assert!(matches!(err, RuntimeError::Cancelled), "got {err:?}");
        assert_eq!(seen, vec!["first"]);

        let cancel2 = AtomicBool::new(false);
        let anthropic_sse = concat!(
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"alpha\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"beta\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let mut seen2 = Vec::new();
        let err2 = parse_anthropic_stream_cancellable(
            std::io::Cursor::new(anthropic_sse),
            Some(&cancel2),
            &mut |chunk| {
                seen2.push(chunk.to_string());
                cancel2.store(true, Ordering::SeqCst);
            },
        )
        .unwrap_err();
        assert!(matches!(err2, RuntimeError::Cancelled), "got {err2:?}");
        assert_eq!(seen2, vec!["alpha"]);
    }

    #[test]
    fn local_presets_resolve_without_api_keys_and_normalize_ollama_host() {
        for (alias, expected_name, expected_url) in [
            ("lmstudio", "lmstudio", "http://localhost:1234/v1"),
            ("lm-studio", "lmstudio", "http://localhost:1234/v1"),
            ("vllm", "vllm", "http://localhost:8000/v1"),
            ("llamacpp", "llamacpp", "http://localhost:8080/v1"),
            ("llama-server", "llamacpp", "http://localhost:8080/v1"),
        ] {
            let cfg = ProviderConfig::resolve(alias, None).unwrap();
            assert_eq!(cfg.name, expected_name);
            assert_eq!(cfg.base_url, expected_url);
            assert!(cfg.key_optional, "{alias} must be key_optional");
        }

        assert_eq!(
            normalize_ollama_host("127.0.0.1:11435").as_deref(),
            Some("http://127.0.0.1:11435/v1")
        );
        assert_eq!(
            normalize_ollama_host("http://192.168.1.50:11434/").as_deref(),
            Some("http://192.168.1.50:11434/v1")
        );
        assert_eq!(
            normalize_ollama_host("https://ollama.internal/v1").as_deref(),
            Some("https://ollama.internal/v1")
        );
        assert_eq!(normalize_ollama_host("   "), None);
    }

    #[test]
    fn prompt_cache_tokens_parse_for_anthropic_and_openai_deepseek_streaming_and_sync() {
        // 1) Anthropic non-streaming
        let anthropic_sync = parse_anthropic_response(&json!({
            "content": [{"type": "text", "text": "cached"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 120,
                "output_tokens": 45,
                "cache_read_input_tokens": 900,
                "cache_creation_input_tokens": 350
            }
        }))
        .unwrap();
        assert_eq!(anthropic_sync.input_tokens, 120);
        assert_eq!(anthropic_sync.output_tokens, 45);
        assert_eq!(anthropic_sync.cache_read_input_tokens, 900);
        assert_eq!(anthropic_sync.cache_creation_input_tokens, 350);

        // 2) Anthropic streaming: cache tokens in message_start, updated in message_delta
        let anthropic_sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":80,\"cache_read_input_tokens\":600,\"cache_creation_input_tokens\":200}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12,\"cache_read_input_tokens\":640,\"cache_creation_input_tokens\":210}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let anthropic_stream =
            parse_anthropic_stream(std::io::Cursor::new(anthropic_sse), &mut |_| {}).unwrap();
        assert_eq!(anthropic_stream.input_tokens, 80);
        assert_eq!(anthropic_stream.output_tokens, 12);
        assert_eq!(anthropic_stream.cache_read_input_tokens, 640);
        assert_eq!(anthropic_stream.cache_creation_input_tokens, 210);

        // 3) Anthropic streaming: cache tokens only in message_start are preserved
        let anthropic_start_only = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":400,\"cache_creation_input_tokens\":100}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let anthropic_stream2 =
            parse_anthropic_stream(std::io::Cursor::new(anthropic_start_only), &mut |_| {})
                .unwrap();
        assert_eq!(anthropic_stream2.cache_read_input_tokens, 400);
        assert_eq!(anthropic_stream2.cache_creation_input_tokens, 100);

        // 4) OpenAI non-streaming (`prompt_tokens_details.cached_tokens`)
        let openai_sync = parse_openai_response(&json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 384}
            }
        }))
        .unwrap();
        assert_eq!(openai_sync.cache_read_input_tokens, 384);
        assert_eq!(openai_sync.cache_creation_input_tokens, 0);

        // 5) DeepSeek non-streaming fallback (`prompt_cache_hit_tokens`)
        let deepseek_sync = parse_openai_response(&json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 20,
                "prompt_cache_hit_tokens": 256
            }
        }))
        .unwrap();
        assert_eq!(deepseek_sync.cache_read_input_tokens, 256);
        assert_eq!(deepseek_sync.cache_creation_input_tokens, 0);

        // 6) OpenAI streaming (`prompt_tokens_details.cached_tokens`)
        let openai_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":600,\"completion_tokens\":30,\"prompt_tokens_details\":{\"cached_tokens\":512}}}\n\n",
            "data: [DONE]\n\n",
        );
        let openai_stream =
            parse_openai_stream(std::io::Cursor::new(openai_sse), &mut |_| {}).unwrap();
        assert_eq!(openai_stream.cache_read_input_tokens, 512);
        assert_eq!(openai_stream.cache_creation_input_tokens, 0);

        // 7) DeepSeek streaming fallback (`prompt_cache_hit_tokens`)
        let deepseek_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":600,\"completion_tokens\":30,\"prompt_cache_hit_tokens\":448}}\n\n",
            "data: [DONE]\n\n",
        );
        let deepseek_stream =
            parse_openai_stream(std::io::Cursor::new(deepseek_sse), &mut |_| {}).unwrap();
        assert_eq!(deepseek_stream.cache_read_input_tokens, 448);
        assert_eq!(deepseek_stream.cache_creation_input_tokens, 0);
    }

    #[test]
    fn probe_provider_auth_verifies_200_401_redaction_404_and_anthropic_headers() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;

        fn spawn_mock(
            status_line: &'static str,
            body: &'static str,
        ) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = Arc::new(Mutex::new(Vec::new()));
            let captured_clone = Arc::clone(&captured);
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    captured_clone.lock().unwrap().push(req);
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            (format!("http://{addr}/v1"), captured, handle)
        }

        // 1) OpenAI-compatible 200 with model list
        let key_env = "MORPHEUS_TEST_AUTH_PROBE_OPENAI_KEY";
        let secret = "sk-test-probe-secret-9876543210";
        unsafe { std::env::set_var(key_env, secret) };
        let (base_url, captured, handle) =
            spawn_mock("200 OK", r#"{"data":[{"id":"m1"},{"id":"m2"}]}"#);
        let mut cfg = ProviderConfig::resolve("openai", Some(&base_url)).unwrap();
        cfg.api_key_env = key_env.into();
        let outcome = probe_provider_auth(&cfg, Duration::from_secs(2));
        let _ = handle.join();
        assert_eq!(
            outcome,
            AuthProbeOutcome::Authenticated {
                status: 200,
                model_count: Some(2),
            }
        );
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].starts_with("GET /v1/models HTTP/"), "{}", reqs[0]);
        assert!(
            reqs[0].to_ascii_lowercase().contains(&format!(
                "authorization: bearer {}",
                secret.to_ascii_lowercase()
            )),
            "{}",
            reqs[0]
        );
        assert!(!reqs[0].contains("/chat/completions"));

        // 2) Anthropic 200 with x-api-key + anthropic-version headers
        let anth_env = "MORPHEUS_TEST_AUTH_PROBE_ANTHROPIC_KEY";
        let anth_secret = "sk-ant-test-probe-secret-123456";
        unsafe { std::env::set_var(anth_env, anth_secret) };
        let (base_url, captured, handle) = spawn_mock("200 OK", r#"{"data":[{"id":"claude-1"}]}"#);
        let mut cfg = ProviderConfig::resolve("anthropic", Some(&base_url)).unwrap();
        cfg.api_key_env = anth_env.into();
        let outcome = probe_provider_auth(&cfg, Duration::from_secs(2));
        let _ = handle.join();
        assert_eq!(
            outcome,
            AuthProbeOutcome::Authenticated {
                status: 200,
                model_count: Some(1),
            }
        );
        let reqs = captured.lock().unwrap();
        assert!(reqs[0].starts_with("GET /v1/models HTTP/"), "{}", reqs[0]);
        let lower = reqs[0].to_ascii_lowercase();
        assert!(lower.contains(&format!("x-api-key: {}", anth_secret.to_ascii_lowercase())));
        assert!(lower.contains("anthropic-version: 2023-06-01"));
        assert!(!lower.contains("/messages"));

        // 3) 401 echoing back the API key must redact it completely
        let (base_url, _captured, handle) = spawn_mock(
            "401 Unauthorized",
            r#"{"error":{"message":"invalid api key sk-test-probe-secret-9876543210 rejected"}}"#,
        );
        let mut cfg = ProviderConfig::resolve("openai", Some(&base_url)).unwrap();
        cfg.api_key_env = key_env.into();
        let outcome = probe_provider_auth(&cfg, Duration::from_secs(2));
        let _ = handle.join();
        match outcome {
            AuthProbeOutcome::Unauthorized { status, detail } => {
                assert_eq!(status, 401);
                assert!(
                    !detail.contains(secret),
                    "API key leaked into probe detail: {detail}"
                );
                assert!(
                    detail.contains("[REDACTED]") || detail.contains("REDACTED"),
                    "{detail}"
                );
            }
            other => panic!("expected Unauthorized, got {other:?}"),
        }

        // 4) 404 maps to Unsupported
        let (base_url, _captured, handle) = spawn_mock("404 Not Found", "not found");
        let mut cfg = ProviderConfig::resolve("openai", Some(&base_url)).unwrap();
        cfg.api_key_env = key_env.into();
        let outcome = probe_provider_auth(&cfg, Duration::from_secs(2));
        let _ = handle.join();
        assert!(matches!(
            outcome,
            AuthProbeOutcome::Unsupported { status: 404, .. }
        ));

        // 5) Missing key on non-local provider returns Unauthorized without network I/O
        let mut cfg = ProviderConfig::resolve("openai", Some("http://127.0.0.1:9/v1")).unwrap();
        cfg.key_optional = false;
        cfg.api_key_env = "MORPHEUS_TEST_AUTH_PROBE_MISSING_KEY_NEVER_SET".into();
        let outcome = probe_provider_auth(&cfg, Duration::from_secs(1));
        assert!(matches!(
            outcome,
            AuthProbeOutcome::Unauthorized { status: 0, .. }
        ));

        unsafe {
            std::env::remove_var(key_env);
            std::env::remove_var(anth_env);
        }
    }

    #[test]
    fn stream_and_transport_errors_distinguish_stalled_from_disconnected() {
        struct FailingReader(std::io::ErrorKind);
        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "simulated socket failure"))
            }
        }
        impl std::io::BufRead for FailingReader {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                Err(std::io::Error::new(self.0, "simulated socket failure"))
            }
            fn consume(&mut self, _amt: usize) {}
        }

        let stalled = parse_openai_stream(FailingReader(std::io::ErrorKind::TimedOut), &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(
            stalled.contains("transport stalled"),
            "expected 'transport stalled', got: {stalled}"
        );
        assert!(
            stalled.contains("retry") || stalled.contains("resume"),
            "expected recovery guidance, got: {stalled}"
        );

        for kind in [
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::ConnectionReset,
        ] {
            let disconnected = parse_openai_stream(FailingReader(kind), &mut |_| {})
                .unwrap_err()
                .to_string();
            assert!(
                disconnected.contains("transport disconnected"),
                "expected 'transport disconnected' for {kind:?}, got: {disconnected}"
            );
            assert!(
                disconnected.contains("retry") || disconnected.contains("resume"),
                "expected recovery guidance for {kind:?}, got: {disconnected}"
            );
        }
    }

    #[test]
    fn openai_and_anthropic_parse_reasoning_without_polluting_text() {
        // 1) OpenAI SSE with reasoning_content + content
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"step 1. \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"step 2.\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"final answer\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut text_deltas = String::new();
        let mut thinking_deltas = String::new();
        let resp = parse_openai_stream_events_until(
            std::io::Cursor::new(sse.as_bytes()),
            &|| false,
            &mut |ev| match ev {
                ProviderStreamEvent::Text(t) => text_deltas.push_str(t),
                ProviderStreamEvent::Thinking(t) => thinking_deltas.push_str(t),
                ProviderStreamEvent::ToolCallDelta(_) => {}
            },
        )
        .unwrap();
        assert_eq!(resp.text, "final answer");
        assert_eq!(text_deltas, "final answer");
        assert_eq!(resp.thinking, "step 1. step 2.");
        assert_eq!(thinking_deltas, "step 1. step 2.");

        // 2) Reasoning-only truncated stream (empty content, no tool_calls, finish_reason=length)
        // must NOT fail with "streaming response ended without content".
        let reasoning_only_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"deep thought\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n"
        );
        let resp = parse_openai_stream_events_until(
            std::io::Cursor::new(reasoning_only_sse.as_bytes()),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(resp.text, "");
        assert_eq!(resp.thinking, "deep thought");
        assert_eq!(resp.stop_reason.as_deref(), Some("length"));

        // 3) Non-streaming OpenAI response with reasoning_content and reasoning
        let non_stream = json!({
            "choices": [{
                "message": {
                    "content": "visible",
                    "reasoning_content": "hidden chain"
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4}
        });
        let resp = parse_openai_response(&non_stream).unwrap();
        assert_eq!(resp.text, "visible");
        assert_eq!(resp.thinking, "hidden chain");

        let non_stream_alt = json!({
            "choices": [{
                "message": {
                    "content": "visible2",
                    "reasoning": "alt chain"
                },
                "finish_reason": "stop"
            }]
        });
        let resp = parse_openai_response(&non_stream_alt).unwrap();
        assert_eq!(resp.text, "visible2");
        assert_eq!(resp.thinking, "alt chain");

        // 4) Anthropic streaming + non-streaming thinking blocks
        let anth_sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"plan \"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"carefully\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let mut anth_text = String::new();
        let mut anth_think = String::new();
        let resp = parse_anthropic_stream_events_until(
            std::io::Cursor::new(anth_sse.as_bytes()),
            &|| false,
            &mut |ev| match ev {
                ProviderStreamEvent::Text(t) => anth_text.push_str(t),
                ProviderStreamEvent::Thinking(t) => anth_think.push_str(t),
                ProviderStreamEvent::ToolCallDelta(_) => {}
            },
        )
        .unwrap();
        assert_eq!(resp.text, "answer");
        assert_eq!(anth_text, "answer");
        assert_eq!(resp.thinking, "plan carefully");
        assert_eq!(anth_think, "plan carefully");

        let anth_non_stream = json!({
            "content": [
                {"type": "thinking", "thinking": "internal"},
                {"type": "text", "text": "external"}
            ],
            "stop_reason": "end_turn"
        });
        let resp = parse_anthropic_response(&anth_non_stream).unwrap();
        assert_eq!(resp.text, "external");
        assert_eq!(resp.thinking, "internal");
    }

    #[test]
    fn openai_tool_call_quirks_for_ollama_and_llamacpp() {
        // Streaming: parallel tool calls omitting `index`, blank `id`, object `arguments`,
        // zero-arg empty string `arguments`, and truncated invalid JSON.
        let sse = concat!(
            // Call 0: no index, empty id, object arguments (Ollama quirk)
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"\",\"function\":{\"name\":\"read\",\"arguments\":{\"path\":\"a.rs\"}}}]}}]}\n\n",
            // Call 1: no index, explicit id, split across two chunks
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"ollama_1\",\"function\":{\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"ollama_1\",\"function\":{\"arguments\":\"\\\"*.rs\\\"}\"}}]}}]}\n\n",
            // Call 2: no index, missing id, empty string arguments (zero-arg tool)
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"name\":\"pwd\",\"arguments\":\"\"}}]}}]}\n\n",
            // Call 3: explicit index, truncated malformed JSON arguments
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":3,\"id\":\"  \",\"function\":{\"name\":\"edit\",\"arguments\":\"{\\\"path\\\":\\\"x\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let resp = parse_openai_stream(std::io::Cursor::new(sse.as_bytes()), &mut |_| {}).unwrap();
        assert_eq!(resp.tool_calls.len(), 4);
        assert_eq!(resp.tool_calls[0].id, "call_0");
        assert_eq!(resp.tool_calls[0].name, "read");
        assert_eq!(resp.tool_calls[0].input, json!({"path": "a.rs"}));

        assert_eq!(resp.tool_calls[1].id, "ollama_1");
        assert_eq!(resp.tool_calls[1].name, "glob");
        assert_eq!(resp.tool_calls[1].input, json!({"pattern": "*.rs"}));

        assert_eq!(resp.tool_calls[2].id, "call_2");
        assert_eq!(resp.tool_calls[2].name, "pwd");
        assert_eq!(resp.tool_calls[2].input, json!({}));

        assert_eq!(resp.tool_calls[3].id, "call_3");
        assert_eq!(resp.tool_calls[3].name, "edit");
        assert_eq!(resp.tool_calls[3].input, Value::Null);

        // Non-streaming: blank id, object arguments, empty string arguments
        let non_stream = json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [
                        {"id": "  ", "function": {"name": "read", "arguments": {"path": "b.rs"}}},
                        {"function": {"name": "pwd", "arguments": ""}}
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let resp = parse_openai_response(&non_stream).unwrap();
        assert_eq!(resp.tool_calls.len(), 2);
        assert_eq!(resp.tool_calls[0].id, "call_0");
        assert_eq!(resp.tool_calls[0].input, json!({"path": "b.rs"}));
        assert_eq!(resp.tool_calls[1].id, "call_1");
        assert_eq!(resp.tool_calls[1].input, json!({}));
    }

    #[test]
    fn streaming_sends_include_usage_and_retries_once_on_unsupported_param_400_and_429() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::Arc;

        fn spawn_capturing_server(
            responses: Vec<Vec<u8>>,
        ) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let bodies_bg = Arc::clone(&bodies);
            let handle = std::thread::spawn(move || {
                for resp in responses {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut content_len = 0usize;
                    let mut header_end = None;
                    while let Ok(n) = stream.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&raw[..pos]);
                                for line in headers.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if raw.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    let body = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    bodies_bg.lock().unwrap().push(body);
                    let _ = stream.write_all(&resp);
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}/v1"), bodies, handle)
        }

        let sse_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let sse_ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        )
        .into_bytes();

        // 1) Server rejects stream_options with 400 -> single compatibility retry strips it & succeeds
        let err_unsupported = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 45\r\nConnection: close\r\n\r\n{\"error\":\"unknown parameter: stream_options\"}".to_vec();
        let (base_url, bodies, handle) =
            spawn_capturing_server(vec![err_unsupported, sse_ok.clone()]);
        let provider = local_http_provider(base_url);
        let mut req = request();
        req.thinking_effort = Some("high".into());
        let resp = provider
            .complete_streaming_until(&req, &|| false, &mut |_| {})
            .unwrap();
        let _ = handle.join();
        assert_eq!(resp.text, "ok");
        assert_eq!(resp.input_tokens, 7);
        let captured = bodies.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let first: Value = serde_json::from_str(&captured[0]).unwrap();
        assert_eq!(first["stream_options"]["include_usage"], json!(true));
        assert_eq!(first["reasoning_effort"], json!("high"));
        let second: Value = serde_json::from_str(&captured[1]).unwrap();
        assert!(second.get("stream_options").is_none());
        assert!(second.get("reasoning_effort").is_none());

        // 2) Ordinary 400 on streaming is NOT retried
        let err_ordinary = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 15\r\nConnection: close\r\n\r\ncontext too big".to_vec();
        let (base_url, bodies, handle) = spawn_capturing_server(vec![err_ordinary]);
        let provider = local_http_provider(base_url);
        let err = provider
            .complete_streaming_until(&request(), &|| false, &mut |_| {})
            .unwrap_err();
        let _ = handle.join();
        assert!(err.to_string().contains("HTTP 400"));
        assert_eq!(bodies.lock().unwrap().len(), 1);

        // 3) Pre-first-byte 429 on SSE open IS retried and succeeds
        let err_429 = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait".to_vec();
        let (base_url, bodies, handle) = spawn_capturing_server(vec![err_429, sse_ok]);
        let provider = local_http_provider(base_url);
        let resp = provider
            .complete_streaming_until(&request(), &|| false, &mut |_| {})
            .unwrap();
        let _ = handle.join();
        assert_eq!(resp.text, "ok");
        assert_eq!(bodies.lock().unwrap().len(), 2);
    }

    #[test]
    fn local_and_oss_presets_and_zero_host_local_detection() {
        let sglang = ProviderConfig::resolve("sglang", None).unwrap();
        assert_eq!(sglang.name, "sglang");
        assert_eq!(sglang.base_url, "http://localhost:30000/v1");
        assert_eq!(sglang.api_key_env, "SGLANG_API_KEY");
        assert!(sglang.key_optional);

        for alias in ["mlx", "mlx-lm", "mlx_lm"] {
            let mlx = ProviderConfig::resolve(alias, None).unwrap();
            assert_eq!(mlx.name, "mlx");
            assert_eq!(mlx.base_url, "http://localhost:8080/v1");
            assert_eq!(mlx.api_key_env, "MLX_API_KEY");
            assert!(mlx.key_optional);
        }

        // All local presets stay key_optional=true even on a remote/LAN base_url
        for local_preset in ["ollama", "lmstudio", "vllm", "llamacpp", "sglang", "mlx"] {
            let lan =
                ProviderConfig::resolve(local_preset, Some("http://192.168.1.42:8000/v1")).unwrap();
            assert!(
                lan.key_optional,
                "{local_preset} on LAN should be key_optional"
            );
        }

        let fireworks = ProviderConfig::resolve("fireworks", None).unwrap();
        assert_eq!(fireworks.base_url, "https://api.fireworks.ai/inference/v1");
        assert_eq!(fireworks.api_key_env, "FIREWORKS_API_KEY");
        assert!(!fireworks.key_optional);

        let cerebras = ProviderConfig::resolve("cerebras", None).unwrap();
        assert_eq!(cerebras.base_url, "https://api.cerebras.ai/v1");
        assert_eq!(cerebras.api_key_env, "CEREBRAS_API_KEY");
        assert!(!cerebras.key_optional);

        let zero_host = ProviderConfig::resolve("custom", Some("http://0.0.0.0:8000/v1")).unwrap();
        assert!(zero_host.key_optional, "0.0.0.0 should be treated as local");
    }

    #[test]
    fn unsloth_preset_normalization_auth_fallback_and_secret_scrubbing() {
        // Pure URL normalization cases
        assert_eq!(
            normalize_unsloth_host("0.0.0.0").as_deref(),
            Some("http://127.0.0.1:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("0.0.0.0:9000").as_deref(),
            Some("http://127.0.0.1:9000/v1")
        );
        assert_eq!(
            normalize_unsloth_host("127.0.0.1").as_deref(),
            Some("http://127.0.0.1:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("gpu-box.local").as_deref(),
            Some("http://gpu-box.local:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("http://192.168.1.50:8888/v1").as_deref(),
            Some("http://192.168.1.50:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("https://unsloth.internal/v1").as_deref(),
            Some("https://unsloth.internal/v1")
        );
        assert_eq!(
            normalize_unsloth_host("http://0.0.0.0:8888/v1").as_deref(),
            Some("http://127.0.0.1:8888/v1")
        );

        // Secret scrubbing includes both Unsloth env vars
        assert!(is_provider_secret_env("UNSLOTH_API_KEY"));
        assert!(is_provider_secret_env("UNSLOTH_STUDIO_AUTH_TOKEN"));

        static UNSLOTH_ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = UNSLOTH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_base = std::env::var_os("UNSLOTH_BASE_URL");
        let prev_host = std::env::var_os("UNSLOTH_HOST");
        let prev_key = std::env::var_os("UNSLOTH_API_KEY");
        let prev_tok = std::env::var_os("UNSLOTH_STUDIO_AUTH_TOKEN");

        unsafe {
            std::env::remove_var("UNSLOTH_BASE_URL");
            std::env::remove_var("UNSLOTH_HOST");
            std::env::remove_var("UNSLOTH_API_KEY");
            std::env::remove_var("UNSLOTH_STUDIO_AUTH_TOKEN");
        }

        for alias in ["unsloth", "unsloth-studio", "unsloth_studio"] {
            let cfg = ProviderConfig::resolve(alias, None).unwrap();
            assert_eq!(cfg.name, "unsloth");
            assert_eq!(cfg.kind, ProviderKind::OpenAiCompatible);
            assert_eq!(cfg.base_url, "http://localhost:8888/v1");
            assert_eq!(cfg.api_key_env, "UNSLOTH_API_KEY");
            assert!(cfg.key_optional);
        }
        let lan = ProviderConfig::resolve("unsloth", Some("http://192.168.1.50:8888/v1")).unwrap();
        assert!(lan.key_optional, "unsloth on LAN must remain key_optional");

        unsafe { std::env::set_var("UNSLOTH_HOST", "0.0.0.0") };
        assert_eq!(
            ProviderConfig::resolve("unsloth", None).unwrap().base_url,
            "http://127.0.0.1:8888/v1"
        );
        unsafe { std::env::set_var("UNSLOTH_BASE_URL", "https://unsloth.internal/v1") };
        assert_eq!(
            ProviderConfig::resolve("unsloth", None).unwrap().base_url,
            "https://unsloth.internal/v1"
        );

        let cfg = ProviderConfig::resolve("unsloth", None).unwrap();
        // Fallback to UNSLOTH_STUDIO_AUTH_TOKEN when UNSLOTH_API_KEY is unset
        unsafe { std::env::set_var("UNSLOTH_STUDIO_AUTH_TOKEN", "sk-unsloth-fallback-token") };
        assert!(cfg.has_api_key());
        assert_eq!(cfg.api_key().unwrap(), "sk-unsloth-fallback-token");
        // UNSLOTH_API_KEY takes precedence over UNSLOTH_STUDIO_AUTH_TOKEN
        unsafe { std::env::set_var("UNSLOTH_API_KEY", "sk-unsloth-primary-key") };
        assert_eq!(cfg.api_key().unwrap(), "sk-unsloth-primary-key");

        unsafe {
            match prev_base {
                Some(v) => std::env::set_var("UNSLOTH_BASE_URL", v),
                None => std::env::remove_var("UNSLOTH_BASE_URL"),
            }
            match prev_host {
                Some(v) => std::env::set_var("UNSLOTH_HOST", v),
                None => std::env::remove_var("UNSLOTH_HOST"),
            }
            match prev_key {
                Some(v) => std::env::set_var("UNSLOTH_API_KEY", v),
                None => std::env::remove_var("UNSLOTH_API_KEY"),
            }
            match prev_tok {
                Some(v) => std::env::set_var("UNSLOTH_STUDIO_AUTH_TOKEN", v),
                None => std::env::remove_var("UNSLOTH_STUDIO_AUTH_TOKEN"),
            }
        }
    }

    #[test]
    fn openai_stream_tool_calls_omit_index_and_continuation_id() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"\\\"src/lib.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"grep\",\"arguments\":\"{\\\"q\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"name\":\"\",\"arguments\":\"\\\"unsloth\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"type\":\"function\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"dir\\\":\\\".\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let resp = parse_openai_stream_events_until(
            std::io::Cursor::new(sse.as_bytes()),
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(resp.tool_calls.len(), 3, "got: {:?}", resp.tool_calls);
        assert_eq!(resp.tool_calls[0].id, "call_a");
        assert_eq!(resp.tool_calls[0].name, "read");
        assert_eq!(resp.tool_calls[0].input, json!({"path": "src/lib.rs"}));
        assert_eq!(resp.tool_calls[1].id, "call_b");
        assert_eq!(resp.tool_calls[1].name, "grep");
        assert_eq!(resp.tool_calls[1].input, json!({"q": "unsloth"}));
        assert_eq!(resp.tool_calls[2].name, "ls");
        assert_eq!(resp.tool_calls[2].input, json!({"dir": "."}));
    }

    #[test]
    fn non_streaming_post_json_retries_unsupported_reasoning_effort_only() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::Arc;

        fn spawn_capturing_server(
            responses: Vec<Vec<u8>>,
        ) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let bodies_bg = Arc::clone(&bodies);
            let handle = std::thread::spawn(move || {
                for resp in responses {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&raw[..pos]);
                                for line in headers.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if raw.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    let body = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    bodies_bg.lock().unwrap().push(body);
                    let _ = stream.write_all(&resp);
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}/v1"), bodies, handle)
        }

        let json_ok_body = r#"{"choices":[{"message":{"content":"non-stream-ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#;
        let json_ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            json_ok_body.len(),
            json_ok_body
        )
        .into_bytes();

        // 1) 422 rejecting reasoning_effort triggers single compatibility retry without reasoning_effort
        let err_422_body = r#"{"error":"extra_forbidden: reasoning_effort"}"#;
        let err_422 = format!(
            "HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err_422_body.len(),
            err_422_body
        )
        .into_bytes();
        let (base_url, bodies, handle) = spawn_capturing_server(vec![err_422, json_ok]);
        let provider = local_http_provider(base_url);
        let mut req = request();
        req.thinking_effort = Some("high".into());
        let resp = provider.complete(&req).unwrap();
        let _ = handle.join();
        assert_eq!(resp.text, "non-stream-ok");
        let captured = bodies.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let first: Value = serde_json::from_str(&captured[0]).unwrap();
        assert_eq!(first["reasoning_effort"], json!("high"));
        let second: Value = serde_json::from_str(&captured[1]).unwrap();
        assert!(second.get("reasoning_effort").is_none());

        // 2) Plain HTTP 400 is never retried
        let err_400 = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 16\r\nConnection: close\r\n\r\ninvalid messages".to_vec();
        let (base_url, bodies, handle) = spawn_capturing_server(vec![err_400]);
        let provider = local_http_provider(base_url);
        let err = provider.complete(&request()).unwrap_err();
        let _ = handle.join();
        assert!(err.to_string().contains("HTTP 400"));
        assert_eq!(bodies.lock().unwrap().len(), 1);

        // 3) Standard OpenAI JSON 400 for Unknown model with `"param":"model"` must NOT retry.
        let unknown_model_body = r#"{"error":{"message":"Unknown model 'nonexistent-model'","type":"invalid_request_error","param":"model","code":"model_not_found"}}"#;
        assert!(
            !is_unsupported_param_error(400, unknown_model_body),
            "standard OpenAI Unknown model JSON 400 must not be classified as unsupported optional param"
        );
        let err_unknown_model = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            unknown_model_body.len(),
            unknown_model_body
        )
        .into_bytes();
        let (base_url, bodies, handle) = spawn_capturing_server(vec![err_unknown_model]);
        let provider = local_http_provider(base_url);
        let mut req = request();
        req.thinking_effort = Some("high".into());
        let err = provider.complete(&req).unwrap_err();
        let _ = handle.join();
        assert!(err.to_string().contains("HTTP 400"));
        assert_eq!(
            bodies.lock().unwrap().len(),
            1,
            "standard OpenAI Unknown model 400 must trigger exactly 1 POST (no retry)"
        );

        // 4) Structural JSON checks: null/absent param with unknown-parameter message retries,
        // while core fields like `messages` or `temperature` do not.
        assert!(is_unsupported_param_error(
            400,
            r#"{"error":{"message":"Additional properties are not allowed","type":"invalid_request_error","param":null}}"#
        ));
        assert!(is_unsupported_param_error(
            400,
            r#"{"error":{"message":"Unrecognized request argument supplied: stream_options","param":"stream_options"}}"#
        ));
        assert!(!is_unsupported_param_error(
            400,
            r#"{"error":{"message":"Unknown parameter value","param":"temperature"}}"#
        ));
    }

    #[test]
    fn normalize_unsloth_host_handles_ipv6_and_rejects_non_http_schemes() {
        // Bare and bracketed IPv6 hosts
        assert_eq!(
            normalize_unsloth_host("::1").as_deref(),
            Some("http://[::1]:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("[::1]").as_deref(),
            Some("http://[::1]:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("[::1]:9999").as_deref(),
            Some("http://[::1]:9999/v1")
        );
        assert_eq!(
            normalize_unsloth_host("::").as_deref(),
            Some("http://127.0.0.1:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("[::]").as_deref(),
            Some("http://127.0.0.1:8888/v1")
        );
        assert_eq!(
            normalize_unsloth_host("[::]:9999").as_deref(),
            Some("http://127.0.0.1:9999/v1")
        );

        // Non-HTTP(S) schemes and whitespace/control characters must return None
        assert_eq!(normalize_unsloth_host("ftp://localhost:8888"), None);
        assert_eq!(normalize_unsloth_host("FTP://localhost:8888/v1"), None);
        assert_eq!(normalize_unsloth_host("ws://localhost:8888"), None);
        assert_eq!(normalize_unsloth_host("http://localhost:8888/v1\n"), None);
        assert_eq!(normalize_unsloth_host("localhost 8888"), None);
        assert_eq!(normalize_unsloth_host("[::1"), None);

        // Verify unsloth_default_base_url falls back from invalid UNSLOTH_BASE_URL to UNSLOTH_HOST
        static UNSLOTH_FALLBACK_LOCK: Mutex<()> = Mutex::new(());
        let _guard = UNSLOTH_FALLBACK_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_base = std::env::var("UNSLOTH_BASE_URL").ok();
        let prev_host = std::env::var("UNSLOTH_HOST").ok();
        std::env::set_var("UNSLOTH_BASE_URL", "ftp://bad-scheme:8888/v1");
        std::env::set_var("UNSLOTH_HOST", "::1");
        assert_eq!(unsloth_default_base_url(), "http://[::1]:8888/v1");
        match prev_base {
            Some(v) => std::env::set_var("UNSLOTH_BASE_URL", v),
            None => std::env::remove_var("UNSLOTH_BASE_URL"),
        }
        match prev_host {
            Some(v) => std::env::set_var("UNSLOTH_HOST", v),
            None => std::env::remove_var("UNSLOTH_HOST"),
        }
    }

    #[test]
    fn provider_errors_preserve_http_status_and_sse_error_for_failover_detection() {
        use crate::failover::{detect_failover_trigger, extract_http_status, FailoverReason};
        use std::io::Write;
        use std::net::TcpListener;

        fn spawn_one_shot_server(resp: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(&resp);
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}/v1"), handle)
        }

        // 1) HTTP 429 with rate limit body
        let body_429 = r#"{"error":{"code":"rate_limit_exceeded","message":"Rate limit reached"}}"#;
        let resp_429 = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_429.len(),
            body_429
        )
        .into_bytes();
        let (base_url, handle) = spawn_one_shot_server(resp_429);
        let provider = local_http_provider(base_url).with_retry_policy(0, Duration::ZERO);
        let err = provider.complete(&request()).unwrap_err();
        let _ = handle.join();
        let err_text = err.to_string();
        assert_eq!(extract_http_status(&err_text), Some(429));
        assert_eq!(
            detect_failover_trigger(&err_text, None),
            Some(FailoverReason::RateLimit429)
        );

        // 2) HTTP 529 overloaded body
        let body_529 =
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let resp_529 = format!(
            "HTTP/1.1 529 Overloaded\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_529.len(),
            body_529
        )
        .into_bytes();
        let (base_url, handle) = spawn_one_shot_server(resp_529);
        let provider = local_http_provider(base_url).with_retry_policy(0, Duration::ZERO);
        let err = provider.complete(&request()).unwrap_err();
        let _ = handle.join();
        let err_text = err.to_string();
        assert_eq!(extract_http_status(&err_text), Some(529));
        assert_eq!(
            detect_failover_trigger(&err_text, None),
            Some(FailoverReason::Overloaded529)
        );

        // 3) Inline OpenAI SSE error event on HTTP 200 stream
        let sse = concat!(
            "data: {\"error\":{\"code\":\"insufficient_quota\",\"message\":\"You exceeded your current quota\"}}\n\n",
            "data: [DONE]\n\n"
        );
        let err =
            parse_openai_stream(std::io::Cursor::new(sse.as_bytes()), &mut |_| {}).unwrap_err();
        assert_eq!(
            detect_failover_trigger(&err.to_string(), None),
            Some(FailoverReason::QuotaExceeded)
        );
    }

    fn local_authed_http_provider(
        base_url: String,
        kind: ProviderKind,
        api_key: &str,
    ) -> HttpProvider {
        HttpProvider {
            config: ProviderConfig {
                name: match kind {
                    ProviderKind::OpenAiCompatible => "test-openai".into(),
                    ProviderKind::Anthropic => "test-anthropic".into(),
                },
                kind,
                base_url,
                api_key_env: String::new(),
                key_optional: true,
            },
            key_pool: ApiKeyPool::new(vec![api_key.to_string()]),
            agent: shared_http_agent(),
            max_retries: 0,
            retry_base_delay: Duration::ZERO,
        }
    }

    #[test]
    fn http_provider_scrubs_api_key_from_all_error_bodies_and_streaming_paths() {
        let secret = "custom-token-secret-XYZ987654321";

        for kind in [ProviderKind::OpenAiCompatible, ProviderKind::Anthropic] {
            // 1) HTTP 401 and HTTP 500 echoing the raw api_key on both complete and complete_streaming.
            for (status_line, body, expected_marker) in [
                (
                    "401 Unauthorized",
                    format!(r#"{{"error":{{"message":"invalid credential {secret} rejected"}}}}"#),
                    "[REDACTED]",
                ),
                (
                    "500 Internal Server Error",
                    format!("upstream exploded while checking {secret}"),
                    "[REDACTED]",
                ),
                // Key straddling the 800-char truncation boundary must be scrubbed before truncation
                // (leaving the truncated `[REDA…` marker instead of a leaked key prefix).
                (
                    "401 Unauthorized",
                    format!("{}{secret} trailing", "x".repeat(795)),
                    "[REDA",
                ),
            ] {
                let raw_http = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes();

                // Non-streaming complete()
                let (base_url, _hits, handle) = spawn_mock_http_server(vec![raw_http.clone()]);
                let provider = local_authed_http_provider(base_url, kind, secret);
                let err = provider.complete(&request()).unwrap_err();
                let _ = handle.join();
                let msg = err.to_string();
                assert!(
                    !msg.contains(secret)
                        && !msg.contains("custom-token-secret")
                        && !msg.contains("custom"),
                    "complete() leaked api_key for {kind:?} {status_line}: {msg}"
                );
                assert!(
                    msg.contains(expected_marker),
                    "expected {expected_marker} marker for {kind:?} {status_line}: {msg}"
                );

                // Streaming complete_streaming()
                let (base_url, _hits, handle) = spawn_mock_http_server(vec![raw_http]);
                let provider = local_authed_http_provider(base_url, kind, secret);
                let err = provider
                    .complete_streaming(&request(), &mut |_| {})
                    .unwrap_err();
                let _ = handle.join();
                let msg = err.to_string();
                assert!(
                    !msg.contains(secret)
                        && !msg.contains("custom-token-secret")
                        && !msg.contains("custom"),
                    "complete_streaming() leaked api_key for {kind:?} {status_line}: {msg}"
                );
                assert!(
                    msg.contains(expected_marker),
                    "expected {expected_marker} marker in streaming error for {kind:?} {status_line}: {msg}"
                );
            }

            // 2) HTTP 200 JSON payload carrying an `"error"` object echoing the api_key.
            let ok_err_body = format!(r#"{{"error":{{"message":"auth failed for {secret}"}}}}"#);
            let ok_err_http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_err_body}",
                ok_err_body.len()
            )
            .into_bytes();
            let (base_url, _hits, handle) = spawn_mock_http_server(vec![ok_err_http]);
            let provider = local_authed_http_provider(base_url, kind, secret);
            let err = provider.complete(&request()).unwrap_err();
            let _ = handle.join();
            let msg = err.to_string();
            assert!(
                !msg.contains(secret),
                "HTTP 200 error payload leaked api_key for {kind:?}: {msg}"
            );
            assert!(msg.contains("[REDACTED]"), "got: {msg}");

            // 3) Inline SSE error event echoing the api_key.
            let sse_err_body = match kind {
                ProviderKind::OpenAiCompatible => format!(
                    "data: {{\"error\":{{\"message\":\"bad token {secret}\"}}}}\n\ndata: [DONE]\n\n"
                ),
                ProviderKind::Anthropic => format!(
                    "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"message\":\"bad token {secret}\"}}}}\n\n"
                ),
            };
            let sse_err_http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse_err_body}",
                sse_err_body.len()
            )
            .into_bytes();
            let (base_url, _hits, handle) = spawn_mock_http_server(vec![sse_err_http]);
            let provider = local_authed_http_provider(base_url, kind, secret);
            let err = provider
                .complete_streaming(&request(), &mut |_| {})
                .unwrap_err();
            let _ = handle.join();
            let msg = err.to_string();
            assert!(
                !msg.contains(secret),
                "inline SSE error leaked api_key for {kind:?}: {msg}"
            );
            assert!(msg.contains("[REDACTED]"), "got: {msg}");
        }

        // 4) probe_provider_auth on HTTP 500 echoing api_key.
        let env_name = "MORPHEUS_TEST_SCRUB_PROBE_500_KEY";
        unsafe { std::env::set_var(env_name, secret) };
        let body = format!("internal error echoing {secret}");
        let raw_500 = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let (base_url, _hits, handle) = spawn_mock_http_server(vec![raw_500]);
        let mut cfg = ProviderConfig::resolve("anthropic", Some(&base_url)).unwrap();
        cfg.api_key_env = env_name.into();
        let outcome = probe_provider_auth(&cfg, Duration::from_secs(2));
        let _ = handle.join();
        unsafe { std::env::remove_var(env_name) };
        match outcome {
            AuthProbeOutcome::Unreachable { detail } => {
                assert!(!detail.contains(secret), "probe 500 leaked key: {detail}");
                assert!(detail.contains("[REDACTED]"), "got: {detail}");
            }
            other => panic!("expected Unreachable for 500, got {other:?}"),
        }
    }

    #[test]
    fn http_provider_and_probe_never_follow_redirects_or_forward_credentials() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        // Sink listener representing an untrusted second host. Must NEVER receive a request.
        let sink_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        sink_listener.set_nonblocking(true).unwrap();
        let sink_addr = sink_listener.local_addr().unwrap();
        let sink_hits = Arc::new(AtomicUsize::new(0));
        let sink_stop = Arc::new(AtomicBool::new(false));
        let sink_hits_bg = Arc::clone(&sink_hits);
        let sink_stop_bg = Arc::clone(&sink_stop);
        let sink_handle = std::thread::spawn(move || {
            while !sink_stop_bg.load(Ordering::Relaxed) {
                match sink_listener.accept() {
                    Ok((mut stream, _)) => {
                        sink_hits_bg.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let secret = "sk-redirect-secret-never-forward-42";
        let env_name = "MORPHEUS_TEST_REDIRECT_PROBE_KEY";
        unsafe { std::env::set_var(env_name, secret) };

        for status_line in [
            "302 Found",
            "307 Temporary Redirect",
            "308 Permanent Redirect",
        ] {
            let redirect_resp = format!(
                "HTTP/1.1 {status_line}\r\nLocation: http://{sink_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes();

            for kind in [ProviderKind::OpenAiCompatible, ProviderKind::Anthropic] {
                // 1) HttpProvider::complete
                let (base_url, primary_hits, handle) =
                    spawn_mock_http_server(vec![redirect_resp.clone()]);
                let provider = local_authed_http_provider(base_url, kind, secret);
                let err = provider.complete(&request()).unwrap_err();
                let _ = handle.join();
                assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
                let msg = err.to_string();
                assert!(
                    msg.contains("redirect"),
                    "expected redirect refusal for complete() {kind:?} {status_line}, got: {msg}"
                );
                assert!(!msg.contains(secret), "leaked secret: {msg}");

                // 2) HttpProvider::complete_streaming
                let (base_url, primary_hits, handle) =
                    spawn_mock_http_server(vec![redirect_resp.clone()]);
                let provider = local_authed_http_provider(base_url, kind, secret);
                let err = provider
                    .complete_streaming(&request(), &mut |_| {})
                    .unwrap_err();
                let _ = handle.join();
                assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
                let msg = err.to_string();
                assert!(
                    msg.contains("redirect"),
                    "expected redirect refusal for complete_streaming() {kind:?} {status_line}, got: {msg}"
                );
                assert!(!msg.contains(secret), "leaked secret: {msg}");

                // 3) probe_provider_auth
                let (base_url, primary_hits, handle) =
                    spawn_mock_http_server(vec![redirect_resp.clone()]);
                let mut cfg = ProviderConfig::resolve(
                    match kind {
                        ProviderKind::OpenAiCompatible => "openai",
                        ProviderKind::Anthropic => "anthropic",
                    },
                    Some(&base_url),
                )
                .unwrap();
                cfg.api_key_env = env_name.into();
                let outcome = probe_provider_auth(&cfg, Duration::from_secs(2));
                let _ = handle.join();
                assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
                assert!(
                    matches!(outcome, AuthProbeOutcome::Unreachable { .. }),
                    "probe_provider_auth must reject {status_line} redirect for {kind:?}, got: {outcome:?}"
                );
            }
        }

        unsafe { std::env::remove_var(env_name) };
        sink_stop.store(true, Ordering::SeqCst);
        let _ = sink_handle.join();
        assert_eq!(
            sink_hits.load(Ordering::SeqCst),
            0,
            "redirect target host must receive zero requests and zero forwarded credentials"
        );
    }

    #[test]
    fn http_provider_and_probe_handle_malformed_colonless_headers_without_panicking() {
        let malformed_payloads: &[(&str, &[u8])] = &[
            (
                "badheaderwithoutcolon_empty",
                b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n",
            ),
            (
                "badheaderwithoutcolon_with_body",
                b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"hi\"}}]}",
            ),
            (
                "colonless_content_length",
                b"HTTP/1.1 200 OK\r\nContent-Length\r\n\r\n",
            ),
            (
                "colonless_retry_after_on_429",
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After\r\n\r\nrate limited",
            ),
        ];

        for &(label, raw) in malformed_payloads {
            // 1) complete_streaming must return Err(RuntimeError::Provider), never panic.
            let (base_url, hits, handle) = spawn_mock_http_server(vec![raw.to_vec()]);
            let provider = local_http_provider(base_url).with_retry_policy(0, Duration::ZERO);
            let err = provider
                .complete_streaming(&request(), &mut |_| {})
                .expect_err(&format!("complete_streaming must fail cleanly on {label}"));
            let _ = handle.join();
            assert!(
                matches!(err, RuntimeError::Provider(_)),
                "{label}: expected RuntimeError::Provider, got {err:?}"
            );
            assert!(
                err.to_string().contains("malformed HTTP response"),
                "{label}: unexpected error message: {err}"
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "{label}: must not retry or fall back on malformed headers"
            );

            // 2) complete must return Err(RuntimeError::Provider), never panic.
            let (base_url, hits, handle) = spawn_mock_http_server(vec![raw.to_vec()]);
            let provider = local_http_provider(base_url).with_retry_policy(0, Duration::ZERO);
            let err = provider
                .complete(&request())
                .expect_err(&format!("complete must fail cleanly on {label}"));
            let _ = handle.join();
            assert!(
                matches!(err, RuntimeError::Provider(_)),
                "{label}: expected RuntimeError::Provider, got {err:?}"
            );
            assert!(
                err.to_string().contains("malformed HTTP response"),
                "{label}: unexpected error message: {err}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 1);

            // 3) probe_provider_auth must return Unreachable, never panic.
            let (base_url, hits, handle) = spawn_mock_http_server(vec![raw.to_vec()]);
            let cfg = ProviderConfig::resolve("ollama", Some(&base_url)).unwrap();
            let outcome = probe_provider_auth(&cfg, Duration::from_secs(2));
            let _ = handle.join();
            assert!(
                matches!(outcome, AuthProbeOutcome::Unreachable { .. }),
                "{label}: expected Unreachable, got {outcome:?}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }

        // 4) Confirm shared_http_agent's connection pool is NOT poisoned after catching panics.
        let (base_url, hits, handle) = spawn_mock_http_server(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length\r\n\r\n".to_vec(),
            ok_openai_http_response("healthy after malformed response"),
        ]);
        let provider = local_http_provider(base_url).with_retry_policy(0, Duration::ZERO);
        assert!(provider.complete(&request()).is_err());
        let ok = provider
            .complete(&request())
            .expect("subsequent request must succeed with unpoisoned agent pool");
        let _ = handle.join();
        assert_eq!(ok.text, "healthy after malformed response");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn multi_key_parsing_dedupes_comma_newline_and_numbered_siblings() {
        let _guard = crate::test_support::env_lock();
        let env_base = "MORPHEUS_TEST_MULTIKEY_ENV";
        let env_1 = format!("{env_base}_1");
        let env_2 = format!("{env_base}_2");
        unsafe {
            std::env::set_var(env_base, " key-a, key-b \nkey-a ");
            std::env::set_var(&env_1, "key-c");
            std::env::set_var(&env_2, "key-b, key-d");
        }
        let cfg = ProviderConfig {
            name: "test-multi".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key_env: env_base.into(),
            key_optional: false,
        };
        let keys = cfg.api_keys().unwrap();
        let primary = cfg.api_key().unwrap();
        unsafe {
            std::env::remove_var(env_base);
            std::env::remove_var(&env_1);
            std::env::remove_var(&env_2);
        }
        assert_eq!(keys, vec!["key-a", "key-b", "key-c", "key-d"]);
        assert_eq!(primary, "key-a");
    }

    #[test]
    fn multi_key_pool_rotates_immediately_on_429_with_zero_sleep_and_scrubs_all_keys() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_auth = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_auth_server = std::sync::Arc::clone(&seen_auth);

        let key1 = "sk-pool-secret-one-11111";
        let key2 = "sk-pool-secret-two-22222";

        let handle = std::thread::spawn(move || {
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                if let Some(auth_line) = req_str
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                {
                    seen_auth_server
                        .lock()
                        .unwrap()
                        .push(auth_line.trim().to_string());
                }
                let resp = match idx {
                    0 => b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 10\r\nConnection: close\r\n\r\nrate limit".to_vec(),
                    1 => ok_openai_http_response("rotated ok"),
                    _ => {
                        let body = format!("leaked {key1} and {key2}");
                        format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .into_bytes()
                    }
                };
                let _ = std::io::Write::write_all(&mut stream, &resp);
            }
        });

        let provider = HttpProvider {
            config: ProviderConfig {
                name: "test-pool".into(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: format!("http://{addr}/v1"),
                api_key_env: String::new(),
                key_optional: true,
            },
            key_pool: ApiKeyPool::new(vec![key1.to_string(), key2.to_string()]),
            agent: shared_http_agent(),
            max_retries: 0,
            retry_base_delay: Duration::from_secs(10),
        };

        // 1) Immediate rotation on 429 with Retry-After: 60 must complete with zero sleep.
        let started = Instant::now();
        let resp = provider.complete(&request()).unwrap();
        assert_eq!(resp.text, "rotated ok");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "429 key rotation must not sleep for Retry-After: {:?}",
            started.elapsed()
        );

        // 2) Error containing both pooled keys must scrub every pooled key.
        let err = provider.complete(&request()).unwrap_err().to_string();
        assert!(!err.contains(key1), "key1 leaked in error: {err}");
        assert!(!err.contains(key2), "key2 leaked in error: {err}");

        let _ = handle.join();
        let auths = seen_auth.lock().unwrap();
        assert_eq!(auths.len(), 3);
        assert!(
            auths[0].contains(key1),
            "first attempt must use key1: {:?}",
            auths
        );
        assert!(
            auths[1].contains(key2),
            "rotated attempt must use key2: {:?}",
            auths
        );
        assert!(
            auths[2].contains(key2),
            "subsequent call must stay on healthy key2: {:?}",
            auths
        );
    }

    #[test]
    fn is_provider_secret_env_recognizes_numbered_siblings_and_morpheus_key() {
        for secret in [
            "OPENAI_API_KEY",
            "OPENAI_API_KEY_0",
            "OPENAI_API_KEY_01",
            "OPENAI_API_KEY_1",
            "OPENAI_API_KEY_16",
            "OPENAI_API_KEY_17",
            "OPENAI_API_KEY_999",
            "ANTHROPIC_API_KEY_2",
            "MORPHEUS_API_KEY",
            "MORPHEUS_API_KEY_1",
            "MORPHEUS_API_KEY_2",
            "MORPHEUS_API_KEY_16",
            "MORPHEUS_API_KEY_99",
            "UNSLOTH_STUDIO_AUTH_TOKEN",
            "UNSLOTH_STUDIO_AUTH_TOKEN_1",
            "UNSLOTH_STUDIO_AUTH_TOKEN_16",
        ] {
            assert!(
                is_provider_secret_env(secret),
                "expected {secret} to be recognized as provider secret env"
            );
        }
        for non_secret in [
            "PATH",
            "HOME",
            "OPENAI_API_KEY_FOO",
            "OPENAI_API_KEY_",
            "MORPHEUS_API_KEY_BETA",
        ] {
            assert!(
                !is_provider_secret_env(non_secret),
                "expected {non_secret} NOT to be recognized as provider secret env"
            );
        }
    }

    #[test]
    fn key_pool_429_with_retry_after_zero_rotates_to_next_key() {
        let pool = ApiKeyPool::new(vec!["k0".into(), "k1".into()]);
        let (idx0, key0) = pool.acquire();
        assert_eq!((idx0, key0.as_str()), (0, "k0"));

        // Retry-After: 0 must still enforce a cooldown floor and rotate to key 1.
        let has_healthy = pool.mark_cooldown_and_has_healthy(idx0, Duration::from_secs(0));
        assert!(has_healthy, "key 1 must still be healthy");

        let (idx1, key1) = pool.acquire();
        assert_eq!(
            (idx1, key1.as_str()),
            (1, "k1"),
            "pool must deterministically rotate to key 1 after Retry-After: 0"
        );
    }

    #[test]
    fn has_api_key_matches_api_keys_for_numbered_siblings_and_delimiter_only_values() {
        let _guard = crate::test_support::env_lock();
        let prev_home = std::env::var_os("HOME");
        let tmp_home = crate::test_support::temp_dir("providers-has-api-key-home");
        let prev_primary = std::env::var_os("OPENAI_API_KEY");
        let prev_siblings: Vec<_> = (1..=16)
            .map(|i| {
                let k = format!("OPENAI_API_KEY_{i}");
                (k.clone(), std::env::var_os(&k))
            })
            .collect();

        unsafe {
            std::env::set_var("HOME", &tmp_home);
            std::env::remove_var("OPENAI_API_KEY");
            for (k, _) in &prev_siblings {
                std::env::remove_var(k);
            }
        }

        let cfg = ProviderConfig::resolve("openai", None).unwrap();
        assert!(!cfg.has_api_key(), "no key configured must return false");

        // Unset primary + set numbered sibling _1 -> true.
        unsafe {
            std::env::set_var("OPENAI_API_KEY_1", "sk-sibling-only-1");
        }
        assert!(
            cfg.has_api_key(),
            "numbered sibling OPENAI_API_KEY_1 must satisfy has_api_key()"
        );
        assert_eq!(cfg.api_keys().unwrap(), vec!["sk-sibling-only-1"]);

        // Delimiter/whitespace-only primary with no siblings -> false.
        unsafe {
            std::env::remove_var("OPENAI_API_KEY_1");
            std::env::set_var("OPENAI_API_KEY", " , ");
        }
        assert!(
            !cfg.has_api_key(),
            "delimiter/whitespace-only OPENAI_API_KEY must return false"
        );
        assert!(cfg.api_keys().is_err());

        unsafe {
            match prev_primary {
                Some(v) => std::env::set_var("OPENAI_API_KEY", v),
                None => std::env::remove_var("OPENAI_API_KEY"),
            }
            for (k, v) in prev_siblings {
                match v {
                    Some(val) => std::env::set_var(&k, val),
                    None => std::env::remove_var(&k),
                }
            }
            match prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_home);
    }

    #[test]
    fn interleaved_parallel_tool_call_deltas_preserve_contiguous_window_for_ttsr_abort() {
        let re = crate::hooks::Regex::new("FORBIDDEN_SECRET_TOKEN").unwrap();

        // 1) OpenAI SSE stream interleaving index 0 and index 1 tool call arguments.
        let openai_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_0\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"content\\\":\\\"FORBIDDEN_\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"SECRET_TOKEN\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"_NEVER_REACHED\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let stop_openai = AtomicBool::new(false);
        let mut window_openai = String::new();
        let res_openai = parse_openai_stream_events_until(
            std::io::Cursor::new(openai_sse.as_bytes()),
            &|| stop_openai.load(Ordering::Relaxed),
            &mut |event| {
                if let ProviderStreamEvent::ToolCallDelta(delta) = event {
                    window_openai.push_str(delta);
                    if re.is_match(&window_openai) {
                        stop_openai.store(true, Ordering::Relaxed);
                    }
                }
            },
        );
        assert!(
            stop_openai.load(Ordering::Relaxed),
            "interleaved OpenAI tool deltas must trip mid-stream TTSR abort: window={window_openai:?}"
        );
        assert!(
            res_openai.is_err(),
            "aborted OpenAI stream must terminate early before trailing chunks"
        );
        assert!(
            !window_openai.contains("_NEVER_REACHED"),
            "OpenAI stream must stop before trailing chunk after abort"
        );

        // 2) Anthropic SSE stream interleaving index 0 and index 1 input_json_delta events.
        let anthropic_sse = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_0\",\"name\":\"write\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"content\\\":\\\"FORBIDDEN_\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"SECRET_TOKEN\\\"}\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"_NEVER_REACHED\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let stop_anthropic = AtomicBool::new(false);
        let mut window_anthropic = String::new();
        let res_anthropic = parse_anthropic_stream_events_until(
            std::io::Cursor::new(anthropic_sse.as_bytes()),
            &|| stop_anthropic.load(Ordering::Relaxed),
            &mut |event| {
                if let ProviderStreamEvent::ToolCallDelta(delta) = event {
                    window_anthropic.push_str(delta);
                    if re.is_match(&window_anthropic) {
                        stop_anthropic.store(true, Ordering::Relaxed);
                    }
                }
            },
        );
        assert!(
            stop_anthropic.load(Ordering::Relaxed),
            "interleaved Anthropic tool deltas must trip mid-stream TTSR abort: window={window_anthropic:?}"
        );
        assert!(
            res_anthropic.is_err(),
            "aborted Anthropic stream must terminate early before trailing chunks"
        );
        assert!(
            !window_anthropic.contains("_NEVER_REACHED"),
            "Anthropic stream must stop before trailing chunk after abort"
        );
    }
}
