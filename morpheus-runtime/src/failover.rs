//! Deterministic 429 / quota-wall auto-failover engine.
//!
//! Pure string classification plus sub-5 ms `PATH`, environment, secret-store,
//! and auth-file presence inspection. Spawns zero subprocesses and performs
//! zero network I/O (Speed Doctrine).

use crate::secrets::SecretStore;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

/// Priority order for automatic failover candidate selection.
pub const FAILOVER_PRIORITY: &[&str] = &[
    "claude", "codex", "agy", "opencode", "pi", "omp", "morpheus",
];

/// Typed reason a turn failure qualifies for 1-keystroke harness failover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverReason {
    /// Upstream HTTP 429 or explicit rate-limit / RPM / TPM throttling.
    RateLimit429,
    /// Account, plan, 5-hour, weekly, billing, or `RESOURCE_EXHAUSTED` quota wall.
    QuotaExceeded,
    /// Upstream HTTP 529 / `overloaded_error` / transient capacity saturation.
    Overloaded529,
    /// Upstream HTTP 403 / `oauth_not_allowed` / blocked org or API credential.
    AuthBlocked403,
    /// Transport stall, gateway timeout (408/504), or upstream deadline exceeded.
    StallTimeout,
}

impl FailoverReason {
    /// Human-readable label for banners and diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::RateLimit429 => "rate limit (429)",
            Self::QuotaExceeded => "quota limit reached",
            Self::Overloaded529 => "provider overloaded (529)",
            Self::AuthBlocked403 => "auth blocked (403)",
            Self::StallTimeout => "stall timeout",
        }
    }

    /// Compact pill/banner tag.
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::RateLimit429 => "429 rate limit",
            Self::QuotaExceeded => "quota wall",
            Self::Overloaded529 => "529 overloaded",
            Self::AuthBlocked403 => "403 auth blocked",
            Self::StallTimeout => "stall timeout",
        }
    }

    /// Stable machine-readable snake_case identifier.
    pub const fn code(self) -> &'static str {
        match self {
            Self::RateLimit429 => "rate_limit_429",
            Self::QuotaExceeded => "quota_exceeded",
            Self::Overloaded529 => "overloaded_529",
            Self::AuthBlocked403 => "auth_blocked_403",
            Self::StallTimeout => "stall_timeout",
        }
    }
}

impl fmt::Display for FailoverReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// One ready alternative harness/provider target for 1-keystroke hotswap failover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverCandidate {
    /// Canonical harness name (`claude`, `codex`, `agy`, `opencode`, `pi`, `morpheus`).
    pub harness: String,
    /// Recommended provider name (e.g. `anthropic`, `openai`, `google`, `deepseek`, `ollama`).
    pub provider: String,
    /// Recommended default model for the target harness/provider.
    pub model: String,
    /// Optional explicit API key env var override (e.g. `GOOGLE_API_KEY` for built-in Gemini).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Short readiness summary (e.g. `"ANTHROPIC_API_KEY"`, `"auth/config"`, `"local ollama"`, `"on PATH"`).
    pub readiness: String,
    /// True when credentials/config or a local runtime were detected without spawning subprocesses.
    pub auth_ready: bool,
}

/// Ranked failover suggestion containing the top pick plus full fallback list for `[Tab]` cycling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverSuggestion {
    /// Highest-priority ready alternative (always equal to `candidates[0]`).
    pub primary: FailoverCandidate,
    /// Ordered list of ready alternative candidates (index 0 is `primary`).
    pub candidates: Vec<FailoverCandidate>,
}

impl FailoverSuggestion {
    /// Candidate at `index`, wrapping cleanly modulo `candidates.len()`.
    pub fn candidate_at(&self, index: usize) -> &FailoverCandidate {
        let len = self.candidates.len();
        if len == 0 {
            &self.primary
        } else {
            &self.candidates[index % len]
        }
    }

    /// Number of alternative candidates available for `[Tab]` cycling.
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

/// Stateful failover plan binding a detected failure reason to ranked fallback options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverPlan {
    pub failed_harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_provider: Option<String>,
    pub reason: FailoverReason,
    pub suggestion: FailoverSuggestion,
    pub selected_index: usize,
}

impl FailoverPlan {
    /// Detect a failover trigger from `(error_text, http_status)` and build a ranked
    /// failover plan excluding `failed_harness` and `tried`.
    pub fn build(
        failed_harness: &str,
        failed_provider: Option<&str>,
        error_text: &str,
        http_status: Option<u16>,
        tried: &[String],
    ) -> Option<Self> {
        let reason = detect_failover_trigger(error_text, http_status)?;
        let suggestion = suggest_failover(failed_harness, failed_provider, tried)?;
        Some(Self {
            failed_harness: canonical_harness(failed_harness),
            failed_provider: failed_provider
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase),
            reason,
            suggestion,
            selected_index: 0,
        })
    }

    /// Currently selected candidate target.
    pub fn selected(&self) -> &FailoverCandidate {
        self.suggestion.candidate_at(self.selected_index)
    }

    /// Advance `[Tab]` selection to the next fallback candidate (wrapping around).
    pub fn cycle_next(&mut self) -> &FailoverCandidate {
        let count = self.suggestion.candidates.len().max(1);
        self.selected_index = (self.selected_index + 1) % count;
        self.selected()
    }

    /// Total number of fallback candidates in this plan.
    pub fn candidate_count(&self) -> usize {
        self.suggestion.candidates.len()
    }
}

/// Canonicalize harness aliases (`builtin` -> `morpheus`).
pub fn canonical_harness(name: &str) -> String {
    let normalized = name.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "builtin" => "morpheus".to_string(),
        _ => normalized,
    }
}

/// Extract an explicit HTTP error status code (400..=599) from an error string
/// without false-matching line numbers, byte counts, or compiler error codes.
pub fn extract_http_status(error_text: &str) -> Option<u16> {
    let lower = error_text.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    // 1. Explicit protocol/field prefixes followed by a 3-digit HTTP error code.
    const PREFIXES: &[&str] = &[
        "http/1.0 ",
        "http/1.1 ",
        "http/2 ",
        "http/2.0 ",
        "http/3 ",
        "http ",
        "http:",
        "status_code=",
        "status_code:",
        "statuscode:",
        "httpstatus:",
        "http_status:",
        "http_status=",
        "\"status\":",
        "\"status_code\":",
        "\"httpstatus\":",
        "\"http_status\":",
        "\"code\":",
        "api error: ",
        "api error:",
        "status: ",
        "status=",
        "status ",
        "error ",
    ];

    for prefix in PREFIXES {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(prefix) {
            let start = search_from + rel + prefix.len();
            if let Some(code) = parse_http_error_code_at(bytes, start) {
                return Some(code);
            }
            search_from = start;
        }
    }

    // 2. Parenthesized failover-relevant HTTP codes such as `failed (429):` or `(529)`.
    for &(code, needle) in &[
        (429u16, "(429)"),
        (529u16, "(529)"),
        (403u16, "(403)"),
        (504u16, "(504)"),
        (408u16, "(408)"),
    ] {
        if lower.contains(needle) {
            return Some(code);
        }
    }

    // 3. Standard HTTP reason-phrase pairs without a prefix.
    for &(code, phrase) in &[
        (429u16, "429 too many requests"),
        (429u16, "429 resource_exhausted"),
        (429u16, "429 rate_limit"),
        (429u16, "429 rate limit"),
        (529u16, "529 overloaded"),
        (403u16, "403 forbidden"),
        (504u16, "504 gateway timeout"),
        (408u16, "408 request timeout"),
    ] {
        if lower.contains(phrase) {
            return Some(code);
        }
    }

    None
}

fn parse_http_error_code_at(bytes: &[u8], mut idx: usize) -> Option<u16> {
    while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t' | b'"' | b'\'') {
        idx += 1;
    }
    if idx + 3 > bytes.len() {
        return None;
    }
    let d0 = bytes[idx];
    let d1 = bytes[idx + 1];
    let d2 = bytes[idx + 2];
    if !(d0.is_ascii_digit() && d1.is_ascii_digit() && d2.is_ascii_digit()) {
        return None;
    }
    // Reject 4+ digit numbers or identifiers like `4290` / `429ms`.
    if let Some(&next) = bytes.get(idx + 3) {
        if next.is_ascii_alphanumeric() {
            return None;
        }
    }
    let code = ((d0 - b'0') as u16) * 100 + ((d1 - b'0') as u16) * 10 + ((d2 - b'0') as u16);
    (400..=599).contains(&code).then_some(code)
}

/// Classify a provider, CLI, or ACP error into a [`FailoverReason`] when it
/// represents a rate limit, quota wall, overload, auth block, or stall timeout.
///
/// Recognizes real vendor error strings across Claude, Codex/OpenAI,
/// Gemini/`agy`, OpenCode, Pi, and generic HTTP/transport errors while ignoring
/// ordinary application, syntax, or local filesystem errors.
pub fn detect_failover_trigger(
    error_text: &str,
    http_status: Option<u16>,
) -> Option<FailoverReason> {
    let trimmed = error_text.trim();
    if trimmed.is_empty() && http_status.is_none() {
        return None;
    }

    let status = http_status.or_else(|| extract_http_status(trimmed));
    let lower = trimmed.to_ascii_lowercase();

    // 1. Quota walls take precedence over generic 429 because OpenAI
    // (`insufficient_quota`), Gemini (`RESOURCE_EXHAUSTED`), and Claude
    // (`5-hour` / `weekly limit`) commonly accompany HTTP 429.
    const QUOTA_PATTERNS: &[&str] = &[
        "insufficient_quota",
        "resource_exhausted",
        "quota_exceeded",
        "quota exceeded",
        "individual quota reached",
        "quota reached",
        "exceeded your current quota",
        "exceeded quota",
        "out of quota",
        "quota exhausted",
        "quota limit",
        "free tier quota",
        "daily quota",
        "monthly quota",
        "api quota",
        "5-hour",
        "5 hour limit",
        "weekly limit",
        "daily limit",
        "usage limit",
        "session limit reached",
        "hit your limit",
        "plan limit",
        "spend limit",
        "billing hard limit",
        "billing_hard_limit",
        "credit balance is too low",
        "insufficient credits",
        "out of credits",
        "budget exceeded",
    ];
    if QUOTA_PATTERNS.iter().any(|p| lower.contains(p))
        || (status == Some(429) && lower.contains("quota"))
    {
        return Some(FailoverReason::QuotaExceeded);
    }

    // 2. Provider overload (Anthropic 529 / `overloaded_error`, capacity saturation).
    const OVERLOAD_PATTERNS: &[&str] = &[
        "overloaded_error",
        "service overloaded",
        "api is overloaded",
        "server is overloaded",
        "temporarily overloaded",
        "model is overloaded",
        "model overloaded",
        "capacity exceeded",
        "over capacity",
        "at capacity",
        "high demand, please try again",
    ];
    if status == Some(529)
        || OVERLOAD_PATTERNS.iter().any(|p| lower.contains(p))
        || (status == Some(503)
            && (lower.contains("overload")
                || lower.contains("capacity")
                || lower.contains("unavailable")))
    {
        return Some(FailoverReason::Overloaded529);
    }

    // 3. Rate limit / HTTP 429 / RPM / TPM throttling.
    const RATE_LIMIT_PATTERNS: &[&str] = &[
        "rate_limit_error",
        "rate_limit_exceeded",
        "ratelimitexceeded",
        "rate limit reached",
        "rate limit exceeded",
        "rate-limit exceeded",
        "rate limited",
        "exceeded rate limit",
        "account's rate limit",
        "too many requests",
        "requests per min",
        "tokens per min",
        "rpm limit",
        "tpm limit",
        "throttlingexception",
        "request throttled",
    ];
    if status == Some(429) || RATE_LIMIT_PATTERNS.iter().any(|p| lower.contains(p)) {
        return Some(FailoverReason::RateLimit429);
    }

    // 4. Auth/account blocked (HTTP 403, Claude `oauth_not_allowed`, gRPC `PERMISSION_DENIED`).
    const AUTH_BLOCKED_PATTERNS: &[&str] = &[
        "oauth_not_allowed",
        "oauth_token_revoked",
        "oauth authentication is currently not allowed",
        "organization has been disabled",
        "account has been disabled",
        "account suspended",
        "api_key_blocked",
        "403 forbidden",
    ];
    let has_api_context = lower.contains("http")
        || lower.contains("api")
        || lower.contains("oauth")
        || lower.contains("acp ")
        || lower.contains("provider")
        || lower.contains("anthropic")
        || lower.contains("openai")
        || lower.contains("gemini")
        || lower.contains("claude")
        || lower.contains("codex");
    if status == Some(403)
        || AUTH_BLOCKED_PATTERNS.iter().any(|p| lower.contains(p))
        || trimmed.contains("PERMISSION_DENIED")
        || (has_api_context && (lower.contains("forbidden") || lower.contains("access denied")))
    {
        return Some(FailoverReason::AuthBlocked403);
    }

    // 5. Stall / timeout failures.
    const STALL_PATTERNS: &[&str] = &[
        "transport stalled",
        "stall timeout",
        "stalled (timed out",
        "deadline_exceeded",
        "deadline exceeded",
        "gateway timeout",
        "request timed out",
        "request timeout",
        "upstream timed out",
        "read timed out",
    ];
    if matches!(status, Some(408 | 504)) || STALL_PATTERNS.iter().any(|p| lower.contains(p)) {
        return Some(FailoverReason::StallTimeout);
    }

    None
}

/// Built-in cloud provider env keys checked in priority order for `morpheus` fallback.
const BUILTIN_PROVIDER_KEYS: &[(&str, &str, &str, Option<&str>)] = &[
    ("ANTHROPIC_API_KEY", "anthropic", "claude-sonnet-5-5", None),
    ("OPENAI_API_KEY", "openai", "gpt-6-luna", None),
    ("GEMINI_API_KEY", "gemini", "gemini-4-neon", None),
    (
        "GOOGLE_API_KEY",
        "gemini",
        "gemini-4-neon",
        Some("GOOGLE_API_KEY"),
    ),
    ("DEEPSEEK_API_KEY", "deepseek", "deepseek-chat", None),
    (
        "OPENROUTER_API_KEY",
        "openrouter",
        "anthropic/claude-sonnet-4.5",
        None,
    ),
    ("XAI_API_KEY", "xai", "grok-4", None),
    ("GROQ_API_KEY", "groq", "llama-3.3-70b-versatile", None),
    ("MISTRAL_API_KEY", "mistral", "mistral-large-latest", None),
    (
        "TOGETHER_API_KEY",
        "together",
        "deepseek-ai/DeepSeek-V3",
        None,
    ),
    (
        "FIREWORKS_API_KEY",
        "fireworks",
        "accounts/fireworks/models/deepseek-v3",
        None,
    ),
    ("CEREBRAS_API_KEY", "cerebras", "llama-3.3-70b", None),
];

/// Suggest the highest-priority ready alternative harness and full fallback list
/// for `[Tab]` cycling, using pure `PATH` + env/secret-store + auth-file checks
/// (<5 ms, zero subprocesses).
///
/// Priority order: `claude` -> `codex` -> `agy` -> `opencode` -> `pi` -> built-in `morpheus`
/// (with detected API key or local Ollama). Excludes `failed_harness` and every harness in `tried`.
pub fn suggest_failover(
    failed_harness: &str,
    failed_provider: Option<&str>,
    tried: &[String],
) -> Option<FailoverSuggestion> {
    let path_var = std::env::var_os("PATH");
    let home = home_dir_from_env(|k| std::env::var(k).ok());
    let store = SecretStore::load().unwrap_or_default();
    suggest_failover_with(
        failed_harness,
        failed_provider,
        tried,
        path_var.as_deref(),
        home.as_deref(),
        |name| std::env::var(name).ok(),
        |name| store.get(name).is_some_and(|v| !v.trim().is_empty()),
    )
}

/// Deterministic, hermetic variant of [`suggest_failover`] with injected `PATH`,
/// home directory, environment lookup, and secret-store lookup.
pub fn suggest_failover_with<F, S>(
    failed_harness: &str,
    failed_provider: Option<&str>,
    tried: &[String],
    path_var: Option<&OsStr>,
    home_dir: Option<&Path>,
    env_lookup: F,
    has_secret: S,
) -> Option<FailoverSuggestion>
where
    F: Fn(&str) -> Option<String>,
    S: Fn(&str) -> bool,
{
    let mut excluded: HashSet<String> = HashSet::with_capacity(tried.len() + 1);
    let failed_canon = canonical_harness(failed_harness);
    if !failed_canon.is_empty() {
        excluded.insert(failed_canon);
    }
    for entry in tried {
        let canon = canonical_harness(entry);
        if !canon.is_empty() {
            excluded.insert(canon);
        }
    }

    let failed_provider_norm = failed_provider
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let path_dirs: Vec<PathBuf> = path_var
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();

    let has_env = |name: &str| env_lookup(name).is_some_and(|v| !v.trim().is_empty());
    let has_key = |name: &str| has_env(name) || has_secret(name);
    let any_provider_key = BUILTIN_PROVIDER_KEYS
        .iter()
        .any(|&(env_name, _, _, _)| has_key(env_name));

    let codex_home = env_lookup("CODEX_HOME")
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|h| h.join(".codex")));
    let xdg_config = env_lookup("XDG_CONFIG_HOME")
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|h| h.join(".config")));
    let xdg_data = env_lookup("XDG_DATA_HOME")
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|h| h.join(".local").join("share")));

    let mut ready_candidates: Vec<FailoverCandidate> = Vec::new();
    let mut path_only_candidates: Vec<FailoverCandidate> = Vec::new();

    for &harness in FAILOVER_PRIORITY {
        if excluded.contains(harness) {
            continue;
        }
        match harness {
            "claude" => {
                if !executable_in_dirs("claude", &path_dirs) {
                    continue;
                }
                let (auth_ready, readiness) = if has_key("ANTHROPIC_API_KEY") {
                    (true, "ANTHROPIC_API_KEY".to_string())
                } else if home_dir.is_some_and(|h| {
                    h.join(".claude").join(".credentials.json").is_file()
                        || h.join(".claude.json").is_file()
                }) {
                    (true, "credentials/config".to_string())
                } else {
                    (false, "on PATH".to_string())
                };
                let candidate = FailoverCandidate {
                    harness: "claude".into(),
                    provider: "anthropic".into(),
                    model: "claude-sonnet-5-5".into(),
                    api_key_env: None,
                    readiness,
                    auth_ready,
                };
                if auth_ready {
                    ready_candidates.push(candidate);
                } else {
                    path_only_candidates.push(candidate);
                }
            }
            "codex" => {
                if !executable_in_dirs("codex", &path_dirs) {
                    continue;
                }
                let (auth_ready, readiness) = if has_key("OPENAI_API_KEY") {
                    (true, "OPENAI_API_KEY".to_string())
                } else if codex_home.as_ref().is_some_and(|d| {
                    d.join("auth.json").is_file() || d.join("config.toml").is_file()
                }) {
                    (true, "auth/config".to_string())
                } else {
                    (false, "on PATH".to_string())
                };
                let candidate = FailoverCandidate {
                    harness: "codex".into(),
                    provider: "openai".into(),
                    model: "gpt-6-luna".into(),
                    api_key_env: None,
                    readiness,
                    auth_ready,
                };
                if auth_ready {
                    ready_candidates.push(candidate);
                } else {
                    path_only_candidates.push(candidate);
                }
            }
            "agy" => {
                if !executable_in_dirs("agy", &path_dirs) {
                    continue;
                }
                let (auth_ready, readiness) =
                    if has_key("GEMINI_API_KEY") || has_key("GOOGLE_API_KEY") {
                        (true, "GEMINI/GOOGLE key".to_string())
                    } else if home_dir.is_some_and(|h| {
                        h.join(".gemini").join("oauth_creds.json").is_file()
                            || h.join(".gemini").join("google_accounts.json").is_file()
                            || h.join(".gemini").join("antigravity-cli").is_dir()
                    }) {
                        (true, "oauth/profile".to_string())
                    } else {
                        (false, "on PATH".to_string())
                    };
                let candidate = FailoverCandidate {
                    harness: "agy".into(),
                    provider: "google".into(),
                    model: "gemini-4-neon-medium".into(),
                    api_key_env: None,
                    readiness,
                    auth_ready,
                };
                if auth_ready {
                    ready_candidates.push(candidate);
                } else {
                    path_only_candidates.push(candidate);
                }
            }
            "opencode" => {
                if !executable_in_dirs("opencode", &path_dirs) {
                    continue;
                }
                let (auth_ready, readiness) = if xdg_data
                    .as_ref()
                    .is_some_and(|d| d.join("opencode").join("auth.json").is_file())
                {
                    (true, "auth.json".to_string())
                } else if any_provider_key {
                    (true, "provider key".to_string())
                } else if xdg_config.as_ref().is_some_and(|d| {
                    d.join("opencode").join("opencode.json").is_file()
                        || d.join("opencode").join("opencode.jsonc").is_file()
                }) {
                    (true, "config".to_string())
                } else {
                    (false, "on PATH".to_string())
                };
                let candidate = FailoverCandidate {
                    harness: "opencode".into(),
                    provider: "openai".into(),
                    model: "openai/gpt-5.6-luna".into(),
                    api_key_env: None,
                    readiness,
                    auth_ready,
                };
                if auth_ready {
                    ready_candidates.push(candidate);
                } else {
                    path_only_candidates.push(candidate);
                }
            }
            "pi" => {
                if !executable_in_dirs("pi", &path_dirs) {
                    continue;
                }
                let (auth_ready, readiness) = if home_dir.is_some_and(|h| {
                    h.join(".pi").join("agent").join("auth.json").is_file()
                        || h.join(".pi").join("agent").join("models.json").is_file()
                }) {
                    (true, "auth/models".to_string())
                } else if any_provider_key {
                    (true, "provider key".to_string())
                } else {
                    (false, "on PATH".to_string())
                };
                let candidate = FailoverCandidate {
                    harness: "pi".into(),
                    provider: "deepseek".into(),
                    model: "deepseek/deepseek-v4-pro".into(),
                    api_key_env: None,
                    readiness,
                    auth_ready,
                };
                if auth_ready {
                    ready_candidates.push(candidate);
                } else {
                    path_only_candidates.push(candidate);
                }
            }
            "omp" => {
                if !executable_in_dirs("omp", &path_dirs) {
                    continue;
                }
                let (auth_ready, readiness) = if home_dir.is_some_and(|h| {
                    let omp_dir = h.join(".omp").join("agent");
                    omp_dir.join("auth.json").is_file()
                        || omp_dir.join("models.json").is_file()
                        || omp_dir.join("agent.db").is_file()
                }) {
                    (true, "auth/models".to_string())
                } else if any_provider_key {
                    (true, "provider key".to_string())
                } else {
                    (false, "on PATH".to_string())
                };
                let candidate = FailoverCandidate {
                    harness: "omp".into(),
                    provider: "deepseek".into(),
                    model: "deepseek/deepseek-v4-pro".into(),
                    api_key_env: None,
                    readiness,
                    auth_ready,
                };
                if auth_ready {
                    ready_candidates.push(candidate);
                } else {
                    path_only_candidates.push(candidate);
                }
            }
            "morpheus" => {
                if let Some(candidate) = detect_ready_builtin_candidate(
                    failed_provider_norm.as_deref(),
                    &path_dirs,
                    &env_lookup,
                    &has_secret,
                ) {
                    ready_candidates.push(candidate);
                }
            }
            _ => {}
        }
    }

    ready_candidates.extend(path_only_candidates);
    let primary = ready_candidates.first()?.clone();
    Some(FailoverSuggestion {
        primary,
        candidates: ready_candidates,
    })
}

fn detect_ready_builtin_candidate<F, S>(
    failed_provider: Option<&str>,
    path_dirs: &[PathBuf],
    env_lookup: &F,
    has_secret: &S,
) -> Option<FailoverCandidate>
where
    F: Fn(&str) -> Option<String>,
    S: Fn(&str) -> bool,
{
    let has_env = |name: &str| env_lookup(name).is_some_and(|v| !v.trim().is_empty());
    let has_key = |name: &str| has_env(name) || has_secret(name);

    // First pass: prefer a ready cloud API key from a *different* provider than
    // the one that just hit a limit.
    let mut same_provider_fallback: Option<FailoverCandidate> = None;
    for &(env_var, provider, model, api_key_env) in BUILTIN_PROVIDER_KEYS {
        if !has_key(env_var) {
            continue;
        }
        let candidate = FailoverCandidate {
            harness: "morpheus".into(),
            provider: provider.into(),
            model: model.into(),
            api_key_env: api_key_env.map(str::to_string),
            readiness: env_var.into(),
            auth_ready: true,
        };
        let same_provider = failed_provider
            .is_some_and(|fp| fp == provider || (fp == "google" && provider == "gemini"));
        if !same_provider {
            return Some(candidate);
        }
        if same_provider_fallback.is_none() {
            same_provider_fallback = Some(candidate);
        }
    }

    if let Some(candidate) = same_provider_fallback {
        return Some(candidate);
    }

    // Local Ollama fallback (only when `ollama` binary or `OLLAMA_HOST` is present).
    if has_env("OLLAMA_HOST") || executable_in_dirs("ollama", path_dirs) {
        return Some(FailoverCandidate {
            harness: "morpheus".into(),
            provider: "ollama".into(),
            model: "kimi-k2.6:cloud".into(),
            api_key_env: None,
            readiness: "local ollama".into(),
            auth_ready: true,
        });
    }

    None
}

fn home_dir_from_env<F>(env_lookup: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup("HOME")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env_lookup("USERPROFILE").filter(|v| !v.trim().is_empty()))
        .map(PathBuf::from)
}

fn executable_in_dirs(program: &str, dirs: &[PathBuf]) -> bool {
    for dir in dirs {
        if is_executable_file(&dir.join(program)) {
            return true;
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                if is_executable_file(&dir.join(format!("{program}.{ext}"))) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::time::Instant;

    fn make_fake_bin(dir: &Path, name: &str) {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
    }

    #[test]
    fn detects_claude_vendor_errors() {
        assert_eq!(
            detect_failover_trigger(
                r#"API Error: 429 {"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed your account's rate limit."}}"#,
                None
            ),
            Some(FailoverReason::RateLimit429)
        );
        assert_eq!(
            detect_failover_trigger("You've hit your 5-hour limit · resets 4pm", None),
            Some(FailoverReason::QuotaExceeded)
        );
        assert_eq!(
            detect_failover_trigger("You have reached your weekly limit for Claude Code", None),
            Some(FailoverReason::QuotaExceeded)
        );
        assert_eq!(
            detect_failover_trigger(
                r#"anthropic returned HTTP 529: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                None
            ),
            Some(FailoverReason::Overloaded529)
        );
        assert_eq!(
            detect_failover_trigger(
                r#"API Error: 403 {"type":"error","error":{"type":"forbidden","message":"oauth_not_allowed"}}"#,
                None
            ),
            Some(FailoverReason::AuthBlocked403)
        );
    }

    #[test]
    fn detects_codex_and_openai_vendor_errors() {
        assert_eq!(
            detect_failover_trigger(
                r#"openai returned HTTP 429: {"error":{"code":"insufficient_quota","message":"You exceeded your current quota, please check your plan and billing details."}}"#,
                None
            ),
            Some(FailoverReason::QuotaExceeded)
        );
        assert_eq!(
            detect_failover_trigger(
                "You've hit your usage limit. Upgrade to Pro or try again later.",
                None
            ),
            Some(FailoverReason::QuotaExceeded)
        );
        assert_eq!(
            detect_failover_trigger(
                "openai returned HTTP 429: Rate limit reached for gpt-5 in organization org-123 on tokens per min",
                None
            ),
            Some(FailoverReason::RateLimit429)
        );
        assert_eq!(
            detect_failover_trigger("rate_limit_exceeded", Some(429)),
            Some(FailoverReason::RateLimit429)
        );
    }

    #[test]
    fn detects_gemini_agy_opencode_pi_and_generic_errors() {
        // Gemini / agy ACP JSON-RPC error
        assert_eq!(
            detect_failover_trigger(
                "ACP session/prompt failed (-32000): RESOURCE_EXHAUSTED: Quota exceeded for metric",
                None
            ),
            Some(FailoverReason::QuotaExceeded)
        );
        assert_eq!(
            detect_failover_trigger(
                "ACP session/prompt failed (-32000): Internal error ({\"status\":\"RESOURCE_EXHAUSTED\",\"httpStatus\":429})",
                None
            ),
            Some(FailoverReason::QuotaExceeded)
        );
        // OpenCode / Pi / generic HTTP 429 & 529
        assert_eq!(
            detect_failover_trigger("opencode error: HTTP 429 Too Many Requests", None),
            Some(FailoverReason::RateLimit429)
        );
        assert_eq!(
            detect_failover_trigger("pi provider failed with status 529: overloaded", None),
            Some(FailoverReason::Overloaded529)
        );
        assert_eq!(
            detect_failover_trigger("", Some(429)),
            Some(FailoverReason::RateLimit429)
        );
        assert_eq!(
            detect_failover_trigger("", Some(529)),
            Some(FailoverReason::Overloaded529)
        );
        assert_eq!(
            detect_failover_trigger("", Some(403)),
            Some(FailoverReason::AuthBlocked403)
        );
        assert_eq!(
            detect_failover_trigger(
                "openai transport stalled (timed out: operation timed out); retry or resume",
                None
            ),
            Some(FailoverReason::StallTimeout)
        );
        assert_eq!(
            detect_failover_trigger("gateway timeout", Some(504)),
            Some(FailoverReason::StallTimeout)
        );
    }

    #[test]
    fn does_not_false_positive_on_ordinary_errors() {
        assert_eq!(detect_failover_trigger("", None), None);
        assert_eq!(
            detect_failover_trigger("error[E0429]: syntax error at line 429", None),
            None
        );
        assert_eq!(
            detect_failover_trigger("read 429 bytes from src/main.rs: unexpected EOF", None),
            None
        );
        assert_eq!(
            detect_failover_trigger("open /etc/shadow: permission denied", None),
            None
        );
        assert_eq!(
            detect_failover_trigger("cargo test failed with exit code 101", None),
            None
        );
        assert_eq!(extract_http_status("line 429 of 529 bytes"), None);
        assert_eq!(
            extract_http_status("openai returned HTTP 429: slow down"),
            Some(429)
        );
        assert_eq!(extract_http_status("API Error: 529 overloaded"), Some(529));
    }

    #[test]
    fn suggest_failover_orders_candidates_and_avoids_cycles() {
        let dir = crate::test_support::temp_dir("failover-order");
        let bin_dir = dir.join("bin");
        let home_dir = dir.join("home");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(home_dir.join(".codex")).unwrap();
        std::fs::create_dir_all(home_dir.join(".gemini")).unwrap();
        std::fs::create_dir_all(home_dir.join(".pi").join("agent")).unwrap();
        std::fs::write(home_dir.join(".codex").join("auth.json"), "{}").unwrap();
        std::fs::write(home_dir.join(".gemini").join("oauth_creds.json"), "{}").unwrap();
        std::fs::write(home_dir.join(".pi").join("agent").join("auth.json"), "{}").unwrap();

        for bin in ["claude", "codex", "agy", "opencode", "pi"] {
            make_fake_bin(&bin_dir, bin);
        }

        let path_val = OsString::from(bin_dir.as_os_str());
        let env: HashMap<&str, &str> = HashMap::from([("OPENAI_API_KEY", "sk-test")]);

        // Claude fails -> priority order should be codex -> agy -> opencode -> pi -> morpheus.
        let started = Instant::now();
        let suggestion = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &[],
            Some(path_val.as_os_str()),
            Some(&home_dir),
            |k| env.get(k).map(|v| (*v).to_string()),
            |_| false,
        )
        .expect("should suggest failover");
        assert!(
            started.elapsed().as_millis() < 200,
            "pure PATH + stat failover suggestion must be instant"
        );

        let names: Vec<&str> = suggestion
            .candidates
            .iter()
            .map(|c| c.harness.as_str())
            .collect();
        assert_eq!(names, vec!["codex", "agy", "opencode", "pi", "morpheus"]);
        assert_eq!(suggestion.primary.harness, "codex");
        assert_eq!(suggestion.candidates.last().unwrap().provider, "openai");

        // Excluding already-tried `codex` and `agy` advances cleanly without cycling.
        let tried = vec!["codex".to_string(), "agy".to_string()];
        let next = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &tried,
            Some(path_val.as_os_str()),
            Some(&home_dir),
            |k| env.get(k).map(|v| (*v).to_string()),
            |_| false,
        )
        .expect("should suggest remaining candidates");
        let next_names: Vec<&str> = next.candidates.iter().map(|c| c.harness.as_str()).collect();
        assert_eq!(next_names, vec!["opencode", "pi", "morpheus"]);

        // Once all alternatives are exhausted, returns None (no infinite cycle).
        let all_tried: Vec<String> = vec![
            "codex".into(),
            "agy".into(),
            "opencode".into(),
            "pi".into(),
            "builtin".into(), // alias for morpheus!
        ];
        let exhausted = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &all_tried,
            Some(path_val.as_os_str()),
            Some(&home_dir),
            |k| env.get(k).map(|v| (*v).to_string()),
            |_| false,
        );
        assert_eq!(exhausted, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggest_failover_prefers_auth_ready_and_clean_path_returns_none() {
        let dir = crate::test_support::temp_dir("failover-clean");
        let empty_bin = dir.join("empty-bin");
        let home_dir = dir.join("empty-home");
        std::fs::create_dir_all(&empty_bin).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();

        // Clean PATH + empty env + empty home -> None.
        let none = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &[],
            Some(empty_bin.as_os_str()),
            Some(&home_dir),
            |_| None,
            |_| false,
        );
        assert_eq!(none, None);

        // Clean PATH + local ollama binary -> built-in morpheus with ollama.
        make_fake_bin(&empty_bin, "ollama");
        let ollama_only = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &[],
            Some(empty_bin.as_os_str()),
            Some(&home_dir),
            |_| None,
            |_| false,
        )
        .expect("ollama should make built-in morpheus ready");
        assert_eq!(ollama_only.primary.harness, "morpheus");
        assert_eq!(ollama_only.primary.provider, "ollama");
        assert!(ollama_only.primary.auth_ready);

        // When `codex` is on PATH without auth files, while `agy` has auth files,
        // `agy` (auth_ready) ranks ahead of `codex` (PATH-only).
        make_fake_bin(&empty_bin, "codex");
        make_fake_bin(&empty_bin, "agy");
        std::fs::create_dir_all(home_dir.join(".gemini")).unwrap();
        std::fs::write(home_dir.join(".gemini").join("oauth_creds.json"), "{}").unwrap();
        let ranked = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &[],
            Some(empty_bin.as_os_str()),
            Some(&home_dir),
            |_| None,
            |_| false,
        )
        .unwrap();
        let names: Vec<&str> = ranked
            .candidates
            .iter()
            .map(|c| c.harness.as_str())
            .collect();
        assert_eq!(names, vec!["agy", "morpheus", "codex"]);
        assert!(ranked.candidates[0].auth_ready);
        assert!(ranked.candidates[1].auth_ready);
        assert!(!ranked.candidates[2].auth_ready);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_morpheus_fallback_avoids_failed_provider_key_first() {
        let env: HashMap<&str, &str> = HashMap::from([
            ("ANTHROPIC_API_KEY", "sk-ant"),
            ("OPENAI_API_KEY", "sk-openai"),
        ]);
        let suggestion = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &[],
            None,
            None,
            |k| env.get(k).map(|v| (*v).to_string()),
            |_| false,
        )
        .expect("morpheus should fall back to non-failed provider key");
        assert_eq!(suggestion.primary.harness, "morpheus");
        assert_eq!(suggestion.primary.provider, "openai");
        assert_eq!(suggestion.primary.readiness, "OPENAI_API_KEY");
    }

    #[test]
    fn failover_plan_cycles_candidates_cleanly() {
        let suggestion = FailoverSuggestion {
            primary: FailoverCandidate {
                harness: "codex".into(),
                provider: "openai".into(),
                model: "gpt-6-luna".into(),
                api_key_env: None,
                readiness: "auth/config".into(),
                auth_ready: true,
            },
            candidates: vec![
                FailoverCandidate {
                    harness: "codex".into(),
                    provider: "openai".into(),
                    model: "gpt-6-luna".into(),
                    api_key_env: None,
                    readiness: "auth/config".into(),
                    auth_ready: true,
                },
                FailoverCandidate {
                    harness: "agy".into(),
                    provider: "google".into(),
                    model: "gemini-4-neon-medium".into(),
                    api_key_env: None,
                    readiness: "oauth/profile".into(),
                    auth_ready: true,
                },
            ],
        };
        let mut plan = FailoverPlan {
            failed_harness: "claude".into(),
            failed_provider: Some("anthropic".into()),
            reason: FailoverReason::RateLimit429,
            suggestion,
            selected_index: 0,
        };
        assert_eq!(plan.selected().harness, "codex");
        assert_eq!(plan.cycle_next().harness, "agy");
        assert_eq!(plan.cycle_next().harness, "codex");
    }

    #[test]
    fn failover_detects_omp_after_pi_before_morpheus_using_agent_db() {
        let dir = crate::test_support::temp_dir("failover-omp");
        let bin_dir = dir.join("bin");
        let home_dir = dir.join("home");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(home_dir.join(".pi").join("agent")).unwrap();
        std::fs::create_dir_all(home_dir.join(".omp").join("agent")).unwrap();
        std::fs::write(home_dir.join(".pi").join("agent").join("auth.json"), "{}").unwrap();
        std::fs::write(home_dir.join(".omp").join("agent").join("agent.db"), "").unwrap();

        for bin in ["pi", "omp"] {
            make_fake_bin(&bin_dir, bin);
        }

        let path_val = OsString::from(bin_dir.as_os_str());
        let env: HashMap<&str, &str> = HashMap::from([("OPENAI_API_KEY", "sk-test")]);

        let suggestion = suggest_failover_with(
            "claude",
            Some("anthropic"),
            &[],
            Some(path_val.as_os_str()),
            Some(&home_dir),
            |k| env.get(k).map(|v| (*v).to_string()),
            |_| false,
        )
        .expect("should suggest failover including omp");
        let names: Vec<&str> = suggestion
            .candidates
            .iter()
            .map(|c| c.harness.as_str())
            .collect();
        assert_eq!(names, vec!["pi", "omp", "morpheus"]);
        assert!(suggestion.candidates[1].auth_ready);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
