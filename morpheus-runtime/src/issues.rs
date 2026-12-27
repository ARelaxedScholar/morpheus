//! Minimal GitHub issue client for Morpheus diagnostic reports.
//!
//! Design constraints:
//!
//! * Authentication reuses the operator's existing `gh` login when available;
//!   `GH_TOKEN` / `GITHUB_TOKEN` take precedence.
//! * Nothing is transmitted until the operator confirms an exact payload.
//! * Duplicate detection is a **read**: it fetches issue metadata/bodies and
//!   compares a local fingerprint. No diagnostic content is sent for it.
//! * All remote issue content is untrusted data: it is only ever displayed as
//!   plain text after sanitization and clamping.
//! * Every request has a bounded connect/read/write timeout.

use crate::diagnostics::sanitize_text;
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default destination for diagnostic reports.
pub const DEFAULT_ISSUE_REPO: &str = "ARelaxedScholar/morpheus";
pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";
pub const DEFAULT_GITHUB_WEB: &str = "https://github.com";
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const GH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoVisibility {
    Public,
    Private,
    Unknown,
}

impl RepoVisibility {
    pub fn label(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_public_warning(self) -> bool {
        !matches!(self, Self::Private)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueTarget {
    pub repo: String,
    pub visibility: RepoVisibility,
    pub api_base: String,
    pub web_base: String,
}

impl IssueTarget {
    /// Resolve the target from the environment, with a fixed default. Unknown
    /// visibility is treated as public by the UI so the operator is warned.
    pub fn from_env() -> Self {
        let repo = std::env::var("MORPHEUS_ISSUE_REPO")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| valid_repo(value))
            .unwrap_or_else(|| DEFAULT_ISSUE_REPO.to_string());
        let visibility = match std::env::var("MORPHEUS_ISSUE_VISIBILITY")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("public") => RepoVisibility::Public,
            Some("private") => RepoVisibility::Private,
            _ if repo == DEFAULT_ISSUE_REPO => RepoVisibility::Public,
            _ => RepoVisibility::Unknown,
        };
        let api_base = std::env::var("MORPHEUS_GITHUB_API")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| valid_base(value))
            .unwrap_or_else(|| DEFAULT_GITHUB_API.to_string());
        let web_base = std::env::var("MORPHEUS_GITHUB_WEB")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| valid_base(value))
            .unwrap_or_else(|| {
                if api_base == DEFAULT_GITHUB_API {
                    DEFAULT_GITHUB_WEB.to_string()
                } else {
                    api_base.clone()
                }
            });
        Self {
            repo,
            visibility,
            api_base,
            web_base,
        }
    }

    pub fn issue_url(&self, number: u64) -> String {
        format!("{}/{}/issues/{number}", self.web_base, self.repo)
    }
}

pub fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && !name.contains('/')
        && owner
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
}

fn valid_base(base: &str) -> bool {
    (base.starts_with("http://") || base.starts_with("https://"))
        && !base.contains(char::is_whitespace)
        && !base.contains('@')
}

/// Where a token came from, for display and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatus {
    pub available: bool,
    pub source: String,
    pub detail: Option<String>,
}

impl AuthStatus {
    pub fn missing(detail: impl Into<String>) -> Self {
        Self {
            available: false,
            source: "missing".into(),
            detail: Some(detail.into()),
        }
    }

    pub fn display(&self) -> String {
        match self.detail.as_deref() {
            Some(detail) => format!("{} ({detail})", self.source),
            None => self.source.clone(),
        }
    }
}

/// Cheap auth probe used by the review pane. It never runs `gh` (which could
/// stall the UI); the token command is resolved on the submission thread.
pub fn auth_status() -> AuthStatus {
    if let Some((_, source)) = env_token() {
        return AuthStatus {
            available: true,
            source: source.into(),
            detail: None,
        };
    }
    if gh_disabled() {
        return AuthStatus::missing("gh CLI disabled; set GH_TOKEN");
    }
    if gh_binary().is_some() {
        return AuthStatus {
            available: true,
            source: "gh auth".into(),
            detail: Some("token resolved on submit".into()),
        };
    }
    AuthStatus::missing("set GH_TOKEN/GITHUB_TOKEN or run gh auth login")
}

#[derive(Debug, Clone)]
pub struct AuthToken {
    pub value: String,
    pub source: String,
}

/// Resolve a token, preferring explicit environment variables over `gh`.
pub fn resolve_token() -> Result<AuthToken, IssueError> {
    if let Some((value, source)) = env_token() {
        return Ok(AuthToken {
            value,
            source: source.to_string(),
        });
    }
    if gh_disabled() {
        return Err(IssueError::NoAuth(
            "no GH_TOKEN/GITHUB_TOKEN and the gh CLI is disabled".into(),
        ));
    }
    if let Some(token) = gh_token() {
        return Ok(AuthToken {
            value: token,
            source: "gh auth".into(),
        });
    }
    Err(IssueError::NoAuth(
        "no GitHub authentication: set GH_TOKEN/GITHUB_TOKEN or run `gh auth login`".into(),
    ))
}

fn env_token() -> Option<(String, &'static str)> {
    for key in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim().to_string();
            if !value.is_empty() {
                return Some((value, key));
            }
        }
    }
    None
}

fn gh_disabled() -> bool {
    std::env::var("MORPHEUS_DISABLE_GH_CLI")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn gh_binary() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("gh");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn gh_token() -> Option<String> {
    let binary = gh_binary()?;
    let mut cmd = Command::new(binary);
    // Strip host provider API keys and unrelated secrets before invoking `gh`.
    crate::hooks::strip_sensitive_env(&mut cmd);
    crate::hooks::spawn_in_own_process_group(&mut cmd);
    let mut child = cmd
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + GH_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = crate::hooks::kill_process_tree(&mut child);
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!token.is_empty()).then_some(token)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueError {
    NoAuth(String),
    RepoInvalid(String),
    Network(String),
    Unauthorized,
    Forbidden(String),
    NotFound(String),
    RateLimited(Option<u64>),
    Http { status: u16, message: String },
    InvalidResponse(String),
}

impl IssueError {
    /// Stable machine-readable classification for diagnostics and tests.
    pub fn class(&self) -> &'static str {
        match self {
            Self::NoAuth(_) => "auth_missing",
            Self::RepoInvalid(_) => "repo_invalid",
            Self::Network(_) => "network",
            Self::Unauthorized => "auth_rejected",
            Self::Forbidden(_) => "permission",
            Self::NotFound(_) => "not_found",
            Self::RateLimited(_) => "rate_limited",
            Self::Http { .. } => "http",
            Self::InvalidResponse(_) => "invalid_response",
        }
    }
}

impl std::fmt::Display for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAuth(message) => write!(f, "{message}"),
            Self::RepoInvalid(repo) => {
                write!(f, "invalid repository {repo:?}: expected owner/name")
            }
            Self::Network(message) => {
                write!(f, "network error: {}", sanitize_text(message))
            }
            Self::Unauthorized => write!(
                f,
                "GitHub rejected the credential (401). Run `gh auth login` or set GH_TOKEN."
            ),
            Self::Forbidden(message) => {
                write!(f, "GitHub refused access (403): {}", sanitize_text(message))
            }
            Self::NotFound(message) => {
                write!(
                    f,
                    "repository or issue not found: {}",
                    sanitize_text(message)
                )
            }
            Self::RateLimited(Some(reset)) => {
                write!(f, "GitHub rate limit exceeded; retry after unix {reset}")
            }
            Self::RateLimited(None) => write!(f, "GitHub rate limit exceeded"),
            Self::Http { status, message } => {
                write!(
                    f,
                    "GitHub returned HTTP {status}: {}",
                    sanitize_text(message)
                )
            }
            Self::InvalidResponse(message) => {
                write!(f, "invalid GitHub response: {}", sanitize_text(message))
            }
        }
    }
}

impl std::error::Error for IssueError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedIssue {
    pub number: u64,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedComment {
    pub url: String,
}

/// One issue returned by the read-only duplicate scan. Its `body` is retained
/// only for local fingerprint comparison; the UI never renders it as markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteIssue {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub body: String,
}

/// Small GitHub REST client with bounded timeouts.
#[derive(Clone)]
pub struct GitHubClient {
    target: IssueTarget,
    token: Option<String>,
    agent: ureq::Agent,
}

impl GitHubClient {
    pub fn new(target: IssueTarget, token: Option<String>) -> Self {
        let agent: ureq::Agent = crate::http::hardened_agent_config()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_per_read(Some(Duration::from_secs(20)))
            .timeout_per_write(Some(Duration::from_secs(20)))
            .build()
            .into();
        Self {
            target,
            token,
            agent,
        }
    }

    /// Create an issue. Requires a token and sends exactly `title` + `body`.
    pub fn submit(&self, title: &str, body: &str) -> Result<CreatedIssue, IssueError> {
        if self.token.is_none() {
            return Err(IssueError::NoAuth(
                "submission requires a GitHub token".into(),
            ));
        }
        let value = self.request(
            "POST",
            &format!("/repos/{}/issues", self.target.repo),
            Some(json!({"title": title, "body": body})),
        )?;
        let number = value
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| IssueError::InvalidResponse("issue number missing".into()))?;
        let url = remote_url(value.get("html_url"), || self.target.issue_url(number));
        Ok(CreatedIssue { number, url })
    }

    /// Fetch one page of issues. This is a read and transmits no diagnostic
    /// content.
    pub fn list_issues(&self) -> Result<Vec<RemoteIssue>, IssueError> {
        let value = self.request(
            "GET",
            &format!(
                "/repos/{}/issues?state=all&per_page=100&sort=created&direction=desc",
                self.target.repo
            ),
            None,
        )?;
        let Some(items) = value.as_array() else {
            return Err(IssueError::InvalidResponse(
                "expected an issue array".into(),
            ));
        };
        let mut issues = Vec::new();
        for item in items {
            // Pull requests share the issues endpoint; they are not duplicates
            // of a defect report.
            if item.get("pull_request").is_some() {
                continue;
            }
            let Some(number) = item.get("number").and_then(Value::as_u64) else {
                continue;
            };
            let title = sanitize_text(
                item.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("(untitled)"),
            );
            let url = remote_url(item.get("html_url"), || self.target.issue_url(number));
            let state = sanitize_text(
                item.get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
            );
            let body = item
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            issues.push(RemoteIssue {
                number,
                title,
                url,
                state,
                body,
            });
        }
        Ok(issues)
    }

    /// Deterministic duplicate identification by local fingerprint comparison.
    pub fn find_duplicates(
        &self,
        fingerprint: &str,
        limit: usize,
    ) -> Result<Vec<RemoteIssue>, IssueError> {
        let fingerprint = fingerprint.trim().to_ascii_lowercase();
        if fingerprint.len() != 64 || !fingerprint.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(IssueError::InvalidResponse(
                "diagnostic fingerprint is malformed".into(),
            ));
        }
        let issues = self.list_issues()?;
        Ok(issues
            .into_iter()
            .filter(|issue| {
                parse_diagnostic_fingerprint(&issue.body)
                    .is_some_and(|candidate| candidate == fingerprint)
            })
            .take(limit.max(1))
            .map(|mut issue| {
                // Once the fingerprint matched, the remote body has served its
                // only purpose. Do not keep untrusted content in the UI state.
                issue.body.clear();
                issue
            })
            .collect())
    }

    /// Comment on an existing issue. Requires a token and an explicit
    /// confirmation in the UI because a diagnostic body is transmitted.
    pub fn comment(&self, number: u64, body: &str) -> Result<CreatedComment, IssueError> {
        if self.token.is_none() {
            return Err(IssueError::NoAuth(
                "commenting requires a GitHub token".into(),
            ));
        }
        let value = self.request(
            "POST",
            &format!("/repos/{}/issues/{number}/comments", self.target.repo),
            Some(json!({"body": body})),
        )?;
        let url = remote_url(value.get("html_url"), || self.target.issue_url(number));
        Ok(CreatedComment { url })
    }

    fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, IssueError> {
        if !valid_repo(&self.target.repo) {
            return Err(IssueError::RepoInvalid(self.target.repo.clone()));
        }
        let endpoint = format!("{}{}", self.target.api_base.trim_end_matches('/'), path);
        let user_agent = format!("morpheus/{}", env!("CARGO_PKG_VERSION"));
        let auth_header = self.token.as_deref().map(|token| format!("Bearer {token}"));
        let outcome = match (method, body) {
            ("POST", Some(body)) => {
                let mut request = self
                    .agent
                    .post(&endpoint)
                    .header("accept", "application/vnd.github+json")
                    .header("x-github-api-version", "2022-11-28")
                    .header("user-agent", &user_agent);
                if let Some(auth) = auth_header.as_deref() {
                    request = request.header("authorization", auth);
                }
                crate::http::send_json_ureq(request, &body)
            }
            _ => {
                let mut request = self
                    .agent
                    .get(&endpoint)
                    .header("accept", "application/vnd.github+json")
                    .header("x-github-api-version", "2022-11-28")
                    .header("user-agent", &user_agent);
                if let Some(auth) = auth_header.as_deref() {
                    request = request.header("authorization", auth);
                }
                crate::http::call_ureq(request)
            }
        };
        match outcome {
            Ok(response) => decode_json(response, "response"),
            Err(crate::http::SafeUreqError::Status(status, response)) => {
                let reset = crate::http::response_header(&response, "x-ratelimit-reset")
                    .and_then(|value| value.parse::<u64>().ok());
                let text = read_limited(response.into_body().into_reader(), MAX_RESPONSE_BYTES)
                    .unwrap_or_default();
                let message = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| text.chars().take(800).collect());
                match status {
                    401 => Err(IssueError::Unauthorized),
                    403 if reset.is_some() => Err(IssueError::RateLimited(reset)),
                    403 => Err(IssueError::Forbidden(message)),
                    404 => Err(IssueError::NotFound(message)),
                    429 => Err(IssueError::RateLimited(reset)),
                    _ => Err(IssueError::Http { status, message }),
                }
            }
            Err(crate::http::SafeUreqError::Transport(transport)) => {
                Err(IssueError::Network(transport.to_string()))
            }
            Err(crate::http::SafeUreqError::MalformedResponse(reason)) => {
                Err(IssueError::InvalidResponse(reason))
            }
        }
    }
}

/// Remote URLs are untrusted data. Accept only a plain HTTP(S) URL without
/// whitespace/control characters; otherwise use the locally built issue URL.
fn remote_url(value: Option<&Value>, fallback: impl FnOnce() -> String) -> String {
    if let Some(raw) = value.and_then(Value::as_str) {
        let text = sanitize_text(raw.trim());
        if (text.starts_with("https://") || text.starts_with("http://"))
            && !text.chars().any(|ch| ch.is_whitespace())
        {
            return text;
        }
    }
    fallback()
}

fn decode_json(response: crate::http::HttpResponse, label: &str) -> Result<Value, IssueError> {
    let text = read_limited(response.into_body().into_reader(), MAX_RESPONSE_BYTES)
        .map_err(|error| IssueError::Network(format!("read {label}: {error}")))?;
    serde_json::from_str::<Value>(&text)
        .map_err(|error| IssueError::InvalidResponse(format!("decode {label}: {error}")))
}

fn read_limited(reader: impl Read, max: u64) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let mut limited = reader.take(max);
    limited.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Parse the versioned fingerprint marker from an issue body. Accepts the HTML
/// comment Morpheus writes and a JSON fallback. The body is remote data: this
/// only extracts 64 hex characters and never interprets anything else.
pub fn parse_diagnostic_fingerprint(body: &str) -> Option<String> {
    // Accept both the HTML-comment marker (`morpheus-diagnostic/v1`) and the
    // legacy/compact `morpheus-diagnostic:v1` spelling. The marker must be near
    // the fingerprint, so ordinary prose mentioning the schema cannot spoof it.
    if let Some(start) = body.find("morpheus-diagnostic") {
        let mut end = start + body[start..].len().min(160);
        while end > start && !body.is_char_boundary(end) {
            end -= 1;
        }
        let tail = &body[start..end];
        if let Some(offset) = tail.find("fingerprint=") {
            let value = &tail[offset + "fingerprint=".len()..];
            let candidate: String = value
                .chars()
                .take_while(|ch| ch.is_ascii_hexdigit())
                .collect();
            if candidate.len() == 64 {
                return Some(candidate.to_ascii_lowercase());
            }
        }
    }
    let key = "\"fingerprint\"";
    let start = body.find(key)?;
    let tail = &body[start + key.len()..];
    let colon = tail.find(':')?;
    let tail = &tail[colon + 1..];
    let quote = tail.find('"')?;
    let value = &tail[quote + 1..];
    let end = value.find('"')?;
    let candidate = &value[..end];
    if candidate.len() == 64 && candidate.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Some(candidate.to_ascii_lowercase());
    }
    None
}

/// Convenience used by the TUI worker thread: resolve auth, submit, and never
/// perform a second network action.
pub fn submit_report(
    target: IssueTarget,
    title: &str,
    body: &str,
) -> Result<CreatedIssue, IssueError> {
    let auth = resolve_token()?;
    let client = GitHubClient::new(target, Some(auth.value));
    client.submit(title, body)
}

/// Resolve auth and fetch duplicate candidates. `None` token is allowed for a
/// public repository read; private repositories surface the GitHub 401/403.
pub fn find_duplicate_reports(
    target: IssueTarget,
    fingerprint: &str,
    limit: usize,
) -> Result<Vec<RemoteIssue>, IssueError> {
    let token = resolve_token().ok().map(|auth| auth.value);
    GitHubClient::new(target, token).find_duplicates(fingerprint, limit)
}

/// Resolve auth and comment on an existing issue.
pub fn comment_report(
    target: IssueTarget,
    number: u64,
    body: &str,
) -> Result<CreatedComment, IssueError> {
    let auth = resolve_token()?;
    GitHubClient::new(target, Some(auth.value)).comment(number, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_target_is_the_project_repo() {
        // Environment in the runtime test process is not the TUI's; validate the
        // constants and parser rather than global env.
        assert_eq!(DEFAULT_ISSUE_REPO, "ARelaxedScholar/morpheus");
        assert!(valid_repo(DEFAULT_ISSUE_REPO));
        assert!(!valid_repo("owner"));
        assert!(!valid_repo("owner/repo/extra"));
        assert!(!valid_repo("own er/repo"));
    }

    #[test]
    fn fingerprint_parser_accepts_marker_and_json() {
        let hex = "a".repeat(64);
        assert_eq!(
            parse_diagnostic_fingerprint(&format!(
                "<!-- morpheus-diagnostic/v1 fingerprint={hex} -->"
            )),
            Some(hex.clone())
        );
        assert_eq!(
            parse_diagnostic_fingerprint(&format!(
                "<!-- morpheus-diagnostic:v1 fingerprint={hex} -->"
            )),
            Some(hex.clone())
        );
        assert_eq!(
            parse_diagnostic_fingerprint(&format!("\"fingerprint\": \"{hex}\"")),
            Some(hex.clone())
        );
        let multibyte = format!(
            "<!-- morpheus-diagnostic/v1 fingerprint={hex} -->\n{}",
            "é".repeat(200)
        );
        assert_eq!(parse_diagnostic_fingerprint(&multibyte), Some(hex));
        assert_eq!(parse_diagnostic_fingerprint("no marker"), None);
    }

    #[test]
    fn repo_url_is_built_locally() {
        let target = IssueTarget {
            repo: "acme/widgets".into(),
            visibility: RepoVisibility::Private,
            api_base: "https://api.github.com".into(),
            web_base: "https://github.com".into(),
        };
        assert_eq!(
            target.issue_url(7),
            "https://github.com/acme/widgets/issues/7"
        );
    }

    #[test]
    fn github_client_rejects_malformed_colonless_headers_without_panicking() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn spawn_malformed(raw: &'static [u8]) -> (String, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(raw);
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}"), handle)
        }

        for raw in [
            b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n[]".as_slice(),
            b"HTTP/1.1 429 Too Many Requests\r\nX-RateLimit-Reset\r\n\r\n{}".as_slice(),
        ] {
            let (api_base, h1) = spawn_malformed(raw);
            let client = GitHubClient::new(
                IssueTarget {
                    repo: "acme/widgets".into(),
                    visibility: RepoVisibility::Public,
                    api_base,
                    web_base: "https://github.com".into(),
                },
                Some("ghp_test".into()),
            );
            let err = client
                .list_issues()
                .expect_err("GET list_issues must fail cleanly on colonless header");
            let _ = h1.join();
            assert!(
                matches!(err, IssueError::InvalidResponse(ref msg) if msg.contains("malformed HTTP response")),
                "unexpected list_issues error: {err:?}"
            );

            let (api_base, h2) = spawn_malformed(raw);
            let client = GitHubClient::new(
                IssueTarget {
                    repo: "acme/widgets".into(),
                    visibility: RepoVisibility::Public,
                    api_base,
                    web_base: "https://github.com".into(),
                },
                Some("ghp_test".into()),
            );
            let err = client
                .submit("bug title", "bug body")
                .expect_err("POST submit must fail cleanly on colonless header");
            let _ = h2.join();
            assert!(
                matches!(err, IssueError::InvalidResponse(ref msg) if msg.contains("malformed HTTP response")),
                "unexpected submit error: {err:?}"
            );
        }
    }
}
