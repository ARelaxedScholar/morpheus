//! In-process `morpheus update`: GitHub Release binaries and fast local builds.
//!
//! Remote updates fetch release metadata over the runtime's existing bounded
//! `ureq` client, verify the tarball against the release `.sha256` asset when
//! present, and replace the destination with a same-directory `rename()`. The
//! running binary is never opened for writing. `--local` builds the workspace
//! with `[profile.local]` and performs the same atomic install from
//! `target/local/morpheus`.

use crate::cli::UpdateArgs;
use crate::App;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// JSON schema emitted by `morpheus update --json`.
pub const UPDATE_SCHEMA: &str = "morpheus-update/v1";

const DEFAULT_API: &str = "https://api.github.com";
const DEFAULT_REPO: &str = "ARelaxedScholar/morpheus";
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_METADATA_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: u64 = 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

/// Typed failure for update operations. `--json` renders it with the same
/// schema as successes so callers can parse both streams identically.
#[derive(Debug)]
pub struct UpdateError(String);

impl UpdateError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    pub fn json(&self) -> Value {
        json!({
            "schema": UPDATE_SCHEMA,
            "status": "error",
            "error": self.0,
        })
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for UpdateError {}

impl From<std::io::Error> for UpdateError {
    fn from(error: std::io::Error) -> Self {
        Self(format!("i/o error: {error}"))
    }
}

/// Result of a check or an install, rendered as `morpheus-update/v1`.
#[derive(Debug)]
pub struct UpdateReport {
    pub status: &'static str,
    pub current: String,
    pub latest: Option<String>,
    pub target: Option<String>,
    pub release: Option<String>,
    pub asset: Option<String>,
    pub checksum: Option<&'static str>,
    pub source: &'static str,
    pub dest: Option<PathBuf>,
    pub updated: bool,
}

impl UpdateReport {
    pub fn json(&self) -> Value {
        json!({
            "schema": UPDATE_SCHEMA,
            "status": self.status,
            "current": self.current,
            "latest": self.latest,
            "target": self.target,
            "release": self.release,
            "asset": self.asset,
            "checksum": self.checksum,
            "source": self.source,
            "dest": self.dest.as_ref().map(|path| path.display().to_string()),
            "updated": self.updated,
        })
    }

    pub fn human(&self) -> String {
        let target = self.target.as_deref().unwrap_or("unknown target");
        match self.status {
            "up_to_date" => format!("morpheus {} is up to date ({target})", self.current),
            "update_available" => format!(
                "morpheus {} -> {} available ({target}); run `morpheus update`",
                self.current,
                self.latest.as_deref().unwrap_or("?"),
            ),
            "local_available" => format!(
                "local build available for morpheus {}; run `morpheus update --local` to build and install",
                self.current,
            ),
            _ => format!(
                "morpheus updated to {} ({target}) at {}",
                self.latest.as_deref().unwrap_or(&self.current),
                self.dest
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "?".to_string()),
            ),
        }
    }
}

/// Run the parsed `update` subcommand.
pub fn run(app: &App, args: &UpdateArgs) -> Result<UpdateReport, UpdateError> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    if args.local {
        run_local(app, args, current)
    } else {
        run_remote(args, current)
    }
}

// ---------------------------------------------------------------------------
// remote updates
// ---------------------------------------------------------------------------

fn run_remote(args: &UpdateArgs, current: String) -> Result<UpdateReport, UpdateError> {
    let target = detect_target().ok_or_else(|| {
        UpdateError::new(format!(
            "unsupported platform {}/{}; pass --local to build from source",
            std::env::consts::ARCH,
            std::env::consts::OS
        ))
    })?;
    let api = env_override("MORPHEUS_UPDATE_API", DEFAULT_API);
    let repo = env_override("MORPHEUS_UPDATE_REPO", DEFAULT_REPO);
    if !valid_repo(&repo) {
        return Err(UpdateError::new(format!(
            "MORPHEUS_UPDATE_REPO must be owner/name, got {repo:?}"
        )));
    }

    let url = release_api_url(&api, &repo, args.version.as_deref());
    let response = morpheus_runtime::http_get(&url, HTTP_TIMEOUT, MAX_METADATA_BYTES)
        .map_err(UpdateError::new)?;
    if response.status == 404 {
        let suffix = args
            .version
            .as_deref()
            .map(|tag| format!(" tag {tag}"))
            .unwrap_or_default();
        return Err(UpdateError::new(format!(
            "no release found for {repo}{suffix}"
        )));
    }
    if !response.is_success() {
        return Err(UpdateError::new(format!(
            "release API returned HTTP {} for {url}",
            response.status
        )));
    }
    let release = parse_release(&response.body)?;
    let latest = release.tag.clone();
    if compare_versions(&current, &latest)? != Ordering::Less {
        let dest = resolve_install_path(args.dest.clone())?;
        return Ok(UpdateReport {
            status: "up_to_date",
            current,
            latest: Some(display_version(&latest)),
            target: Some(target.to_string()),
            release: Some(latest),
            asset: None,
            checksum: None,
            source: "remote",
            dest: Some(dest),
            updated: false,
        });
    }

    let asset_name = format!("morpheus-{target}.tar.gz");
    let asset = release.asset(&asset_name).cloned().ok_or_else(|| {
        UpdateError::new(format!(
            "release {} has no target asset {asset_name}",
            release.tag
        ))
    })?;
    let checksum_asset = release.asset(&format!("{asset_name}.sha256")).cloned();
    let dest = resolve_install_path(args.dest.clone())?;

    if args.check {
        return Ok(UpdateReport {
            status: "update_available",
            current,
            latest: Some(display_version(&latest)),
            target: Some(target.to_string()),
            release: Some(latest),
            asset: Some(asset_name),
            checksum: checksum_asset.as_ref().map(|_| "available"),
            source: "remote",
            dest: Some(dest),
            updated: false,
        });
    }

    let payload = fetch_bytes(&asset.url, MAX_DOWNLOAD_BYTES)?;
    let checksum = match checksum_asset {
        Some(checksum_asset) => {
            let bytes = fetch_bytes(&checksum_asset.url, MAX_CHECKSUM_BYTES)?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| UpdateError::new("release `.sha256` asset is not valid UTF-8"))?;
            verify_checksum(&payload, text)?;
            "verified"
        }
        // Older releases predate the `.sha256` asset; install them only when
        // no checksum was published, and report that fact.
        None => "missing",
    };
    extract_and_install(&payload, &dest)?;

    Ok(UpdateReport {
        status: "updated",
        current,
        latest: Some(display_version(&latest)),
        target: Some(target.to_string()),
        release: Some(latest),
        asset: Some(asset_name),
        checksum: Some(checksum),
        source: "remote",
        dest: Some(dest),
        updated: true,
    })
}

#[derive(Debug, Clone)]
struct Release {
    tag: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone)]
struct ReleaseAsset {
    name: String,
    url: String,
}

impl Release {
    fn asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

fn parse_release(body: &[u8]) -> Result<Release, UpdateError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| UpdateError::new(format!("release metadata is not JSON: {error}")))?;
    let tag = value
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| UpdateError::new("release metadata has no tag_name"))?
        .to_string();
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .map(|assets| {
            assets
                .iter()
                .filter_map(|asset| {
                    let name = asset.get("name").and_then(Value::as_str)?.to_string();
                    let url = asset
                        .get("browser_download_url")
                        .and_then(Value::as_str)
                        .or_else(|| asset.get("url").and_then(Value::as_str))?
                        .to_string();
                    Some(ReleaseAsset { name, url })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release { tag, assets })
}

fn fetch_bytes(url: &str, max_bytes: u64) -> Result<Vec<u8>, UpdateError> {
    let response =
        morpheus_runtime::http_get(url, HTTP_TIMEOUT, max_bytes).map_err(UpdateError::new)?;
    if !response.is_success() {
        return Err(UpdateError::new(format!(
            "download {url} returned HTTP {}",
            response.status
        )));
    }
    Ok(response.body)
}

fn env_override(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    parts.next().is_none()
        && !owner.is_empty()
        && !name.is_empty()
        && !repo.chars().any(char::is_whitespace)
}

fn release_api_url(api: &str, repo: &str, version: Option<&str>) -> String {
    let base = api.trim_end_matches('/');
    match version {
        Some(tag) => format!(
            "{base}/repos/{repo}/releases/tags/{}",
            encode_path_segment(tag)
        ),
        None => format!("{base}/repos/{repo}/releases/latest"),
    }
}

fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// local updates
// ---------------------------------------------------------------------------

fn run_local(app: &App, args: &UpdateArgs, current: String) -> Result<UpdateReport, UpdateError> {
    let dest = resolve_install_path(args.dest.clone())?;
    let target = detect_target().unwrap_or("unknown").to_string();
    if args.check {
        return Ok(UpdateReport {
            status: "local_available",
            latest: Some(current.clone()),
            current,
            target: Some(target),
            release: None,
            asset: None,
            checksum: None,
            source: "local",
            dest: Some(dest),
            updated: false,
        });
    }
    if !app.dir.is_dir() {
        return Err(UpdateError::new(format!(
            "workspace {} does not exist",
            app.dir.display()
        )));
    }

    let target_dir = cargo_target_dir(app)?;
    build_local(app)?;
    let built = target_dir.join("local").join(executable_name());
    if !built.is_file() {
        return Err(UpdateError::new(format!(
            "local build did not produce {}",
            built.display()
        )));
    }
    install_from_file(&built, &dest)?;

    Ok(UpdateReport {
        status: "updated",
        current: current.clone(),
        latest: Some(current),
        target: Some(target),
        release: None,
        asset: None,
        checksum: None,
        source: "local",
        dest: Some(dest),
        updated: true,
    })
}

fn cargo_program() -> std::ffi::OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"))
}

fn cargo_target_dir(app: &App) -> Result<PathBuf, UpdateError> {
    let output = Command::new(cargo_program())
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(&app.dir)
        .output()
        .map_err(|error| UpdateError::new(format!("cannot run cargo: {error}")))?;
    if !output.status.success() {
        return Err(UpdateError::new(format!(
            "cargo metadata failed:\n{}",
            tail(&String::from_utf8_lossy(&output.stderr), 4000)
        )));
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| UpdateError::new(format!("cargo metadata is not JSON: {error}")))?;
    value
        .get("target_directory")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| UpdateError::new("cargo metadata has no target_directory"))
}

fn build_local(app: &App) -> Result<(), UpdateError> {
    let output = Command::new(cargo_program())
        .args(["build", "--profile", "local", "-p", "morpheus-cli"])
        .current_dir(&app.dir)
        .output()
        .map_err(|error| UpdateError::new(format!("cannot run cargo: {error}")))?;
    if !output.status.success() {
        return Err(UpdateError::new(format!(
            "local build failed:\n{}",
            tail(&String::from_utf8_lossy(&output.stderr), 4000)
        )));
    }
    Ok(())
}

fn executable_name() -> &'static str {
    if cfg!(windows) {
        "morpheus.exe"
    } else {
        "morpheus"
    }
}

fn tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

// ---------------------------------------------------------------------------
// install path and atomic replacement
// ---------------------------------------------------------------------------

/// `--dest`, else the running binary when it is a real install (not a Cargo
/// `target/` build), else `~/.local/bin/morpheus`.
fn resolve_install_path(dest: Option<PathBuf>) -> Result<PathBuf, UpdateError> {
    resolve_install_path_from(dest, std::env::current_exe().ok(), home_dir())
}

fn resolve_install_path_from(
    dest: Option<PathBuf>,
    current: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<PathBuf, UpdateError> {
    if let Some(dest) = dest {
        return Ok(dest);
    }
    let current = current.map(morpheus_runtime::sanitize_deleted_exe_path);
    if let Some(path) = current.as_ref() {
        let in_cargo_target = path
            .components()
            .any(|component| component.as_os_str() == "target");
        if !in_cargo_target {
            return Ok(path.clone());
        }
    }
    if let Some(home) = home {
        return Ok(home.join(".local").join("bin").join(executable_name()));
    }
    current.ok_or_else(|| UpdateError::new("cannot resolve install path; pass --dest"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn install_from_file(source: &Path, dest: &Path) -> Result<(), UpdateError> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    if dest.is_dir() {
        return Err(UpdateError::new(format!(
            "destination {} is a directory",
            dest.display()
        )));
    }
    if same_path(source, dest) {
        return Ok(());
    }
    let temp = parent.join(format!(".morpheus-update-{}.tmp", unique_suffix()));
    let result = (|| -> Result<(), UpdateError> {
        std::fs::copy(source, &temp)?;
        set_executable(&temp)?;
        if let Ok(file) = std::fs::File::open(&temp) {
            let _ = file.sync_all();
        }
        std::fs::rename(&temp, dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

#[cfg(unix)]
fn set_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions)
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Extract only the `morpheus` member into a temp directory beside the
/// destination, then atomically rename it into place. The existing binary is
/// never opened for writing, so a bad download cannot corrupt it.
fn extract_and_install(payload: &[u8], dest: &Path) -> Result<(), UpdateError> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    if dest.is_dir() {
        return Err(UpdateError::new(format!(
            "destination {} is a directory",
            dest.display()
        )));
    }

    let workdir = parent.join(format!(".morpheus-update-{}", unique_suffix()));
    let result = (|| -> Result<(), UpdateError> {
        std::fs::create_dir_all(&workdir)?;
        let archive = workdir.join("payload.tar.gz");
        std::fs::write(&archive, payload)?;

        let listing = Command::new("tar")
            .args(["-tzf"])
            .arg(&archive)
            .output()
            .map_err(|error| UpdateError::new(format!("cannot run tar: {error}")))?;
        if !listing.status.success() {
            return Err(UpdateError::new(format!(
                "tar could not list the release archive:\n{}",
                tail(&String::from_utf8_lossy(&listing.stderr), 2000)
            )));
        }
        let member = std::str::from_utf8(&listing.stdout)
            .ok()
            .and_then(find_member)
            .ok_or_else(|| {
                UpdateError::new("release archive does not contain a `morpheus` binary")
            })?;

        let extraction = Command::new("tar")
            .args(["-xzf"])
            .arg(&archive)
            .arg("-C")
            .arg(&workdir)
            .arg(&member)
            .output()
            .map_err(|error| UpdateError::new(format!("cannot run tar: {error}")))?;
        if !extraction.status.success() {
            return Err(UpdateError::new(format!(
                "tar could not extract the release archive:\n{}",
                tail(&String::from_utf8_lossy(&extraction.stderr), 2000)
            )));
        }

        let extracted = workdir.join("morpheus");
        let metadata = std::fs::symlink_metadata(&extracted)?;
        if !metadata.file_type().is_file() {
            return Err(UpdateError::new(
                "release archive did not produce a regular `morpheus` file",
            ));
        }
        set_executable(&extracted)?;
        std::fs::rename(&extracted, dest)?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&workdir);
    result
}

/// Find the archive member that is exactly `morpheus` (or `./morpheus`).
fn find_member(listing: &str) -> Option<String> {
    listing.lines().find_map(|line| {
        let member = line.trim().trim_start_matches("./");
        (member == "morpheus").then(|| line.trim().to_string())
    })
}

// ---------------------------------------------------------------------------
// versions, targets, checksums
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    core: [u64; 3],
    pre: Vec<PreId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreId {
    Numeric(u64),
    Alpha(String),
}

impl Version {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let raw = raw
            .strip_prefix('v')
            .or_else(|| raw.strip_prefix('V'))
            .unwrap_or(raw);
        let raw = raw.split_once('+').map(|(core, _)| core).unwrap_or(raw);
        let (core, pre) = match raw.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (raw, None),
        };

        let mut numbers = [0u64; 3];
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return None;
        }
        for (index, part) in parts.iter().enumerate() {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            numbers[index] = part.parse().ok()?;
        }

        let pre = match pre {
            None => Vec::new(),
            Some(text) => {
                if text.is_empty() {
                    return None;
                }
                let mut identifiers = Vec::new();
                for identifier in text.split('.') {
                    if identifier.is_empty()
                        || !identifier
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    {
                        return None;
                    }
                    if identifier.bytes().all(|byte| byte.is_ascii_digit()) {
                        identifiers.push(PreId::Numeric(identifier.parse().ok()?));
                    } else {
                        identifiers.push(PreId::Alpha(identifier.to_string()));
                    }
                }
                identifiers
            }
        };
        Some(Self { core: numbers, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => compare_prerelease(&self.pre, &other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(left: &[PreId], right: &[PreId]) -> Ordering {
    for (a, b) in left.iter().zip(right) {
        let ordering = match (a, b) {
            (PreId::Numeric(a), PreId::Numeric(b)) => a.cmp(b),
            // Numeric identifiers have lower precedence than alphanumeric ones.
            (PreId::Numeric(_), PreId::Alpha(_)) => Ordering::Less,
            (PreId::Alpha(_), PreId::Numeric(_)) => Ordering::Greater,
            (PreId::Alpha(a), PreId::Alpha(b)) => a.cmp(b),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn compare_versions(current: &str, candidate: &str) -> Result<Ordering, UpdateError> {
    let current = Version::parse(current)
        .ok_or_else(|| UpdateError::new(format!("cannot parse current version {current:?}")))?;
    let candidate = Version::parse(candidate)
        .ok_or_else(|| UpdateError::new(format!("cannot parse release version {candidate:?}")))?;
    Ok(current.cmp(&candidate))
}

fn display_version(tag: &str) -> String {
    tag.trim()
        .strip_prefix('v')
        .or_else(|| tag.trim().strip_prefix('V'))
        .unwrap_or(tag.trim())
        .to_string()
}

fn detect_target() -> Option<&'static str> {
    target_triple(std::env::consts::ARCH, std::env::consts::OS)
}

fn target_triple(arch: &str, os: &str) -> Option<&'static str> {
    match (arch, os) {
        ("x86_64", "linux") => Some("x86_64-unknown-linux-gnu"),
        ("aarch64", "linux") => Some("aarch64-unknown-linux-gnu"),
        ("x86_64", "macos") => Some("x86_64-apple-darwin"),
        ("aarch64", "macos") => Some("aarch64-apple-darwin"),
        _ => None,
    }
}

fn parse_checksum(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|token| token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|token| token.to_ascii_lowercase())
}

fn verify_checksum(payload: &[u8], published: &str) -> Result<(), UpdateError> {
    let expected = parse_checksum(published).ok_or_else(|| {
        UpdateError::new("release `.sha256` asset does not contain a SHA-256 digest")
    })?;
    let actual = morpheus_runtime::sha256_hex(payload);
    if actual == expected {
        Ok(())
    } else {
        Err(UpdateError::new(format!(
            "checksum mismatch: expected {expected}, got {actual}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_normalize_leading_v_and_order_semver() {
        assert_eq!(
            compare_versions("0.2.0", "v0.2.0").unwrap(),
            Ordering::Equal
        );
        assert_eq!(
            compare_versions("v0.2.0", "v0.3.0").unwrap(),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("1.0.0", "v0.9.9").unwrap(),
            Ordering::Greater
        );
        // A release outranks its own prereleases.
        assert_eq!(
            compare_versions("0.2.0", "0.2.0-beta.3").unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions("0.2.0-beta.3", "0.2.0-beta.10").unwrap(),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("0.2.0-beta.3", "0.2.0+build.7").unwrap(),
            Ordering::Less
        );
        // Numeric prerelease identifiers sort below alphanumeric ones.
        assert_eq!(
            compare_versions("1.0.0-1", "1.0.0-alpha").unwrap(),
            Ordering::Less
        );
        assert!(Version::parse("not-a-version").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
    }

    #[test]
    fn target_detection_maps_only_shipped_triples() {
        assert_eq!(
            target_triple("x86_64", "linux"),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            target_triple("aarch64", "linux"),
            Some("aarch64-unknown-linux-gnu")
        );
        assert_eq!(
            target_triple("x86_64", "macos"),
            Some("x86_64-apple-darwin")
        );
        assert_eq!(
            target_triple("aarch64", "macos"),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(target_triple("riscv64", "linux"), None);
        assert_eq!(target_triple("x86_64", "windows"), None);
        // The running host must map to one of the shipped triples.
        assert!(detect_target().is_some());
    }

    #[test]
    fn checksum_verification_accepts_standard_sum_output_and_fails_closed() {
        let payload = b"release payload";
        let digest = morpheus_runtime::sha256_hex(payload);
        let published = format!("{digest}  morpheus-x86_64-unknown-linux-gnu.tar.gz\n");
        assert!(verify_checksum(payload, &published).is_ok());

        let wrong = "0".repeat(64);
        let error = verify_checksum(payload, &format!("{wrong}  file\n")).unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"), "{error}");

        assert!(verify_checksum(payload, "no digest here").is_err());
    }

    #[test]
    fn release_metadata_selects_only_the_exact_target_asset() {
        let body = br#"{
            "tag_name": "v1.0.0",
            "assets": [
                {"name": "morpheus-x86_64-unknown-linux-gnu.tar.gz", "browser_download_url": "https://example/linux"},
                {"name": "morpheus-aarch64-apple-darwin.tar.gz", "url": "https://example/mac"}
            ]
        }"#;
        let release = parse_release(body).unwrap();
        assert_eq!(release.tag, "v1.0.0");
        assert!(release
            .asset("morpheus-x86_64-unknown-linux-gnu.tar.gz")
            .is_some());
        assert!(release
            .asset("morpheus-aarch64-unknown-linux-gnu.tar.gz")
            .is_none());
        assert_eq!(
            release
                .asset("morpheus-aarch64-apple-darwin.tar.gz")
                .map(|asset| asset.url.as_str()),
            Some("https://example/mac")
        );
        assert!(parse_release(br#"{"assets": []}"#).is_err());
    }

    #[test]
    fn release_urls_use_latest_or_a_specific_tag() {
        assert_eq!(
            release_api_url("https://api.github.com/", "owner/repo", None),
            "https://api.github.com/repos/owner/repo/releases/latest"
        );
        assert_eq!(
            release_api_url("https://api.github.com", "owner/repo", Some("v1.2.3")),
            "https://api.github.com/repos/owner/repo/releases/tags/v1.2.3"
        );
        assert_eq!(encode_path_segment("v1.2.3+ci"), "v1.2.3%2Bci");
    }

    #[test]
    fn archive_member_lookup_accepts_root_and_dot_slash() {
        assert_eq!(find_member("morpheus\n").as_deref(), Some("morpheus"));
        assert_eq!(find_member("./morpheus\n").as_deref(), Some("./morpheus"));
        assert_eq!(find_member("nested/morpheus\n"), None);
        assert_eq!(find_member("other\n"), None);
    }

    #[test]
    fn resolve_install_path_sanitizes_deleted_current_exe() {
        let deleted_install = PathBuf::from("/opt/morpheus/bin/morpheus (deleted)");
        let home = PathBuf::from("/home/tester");
        let resolved =
            resolve_install_path_from(None, Some(deleted_install), Some(home.clone())).unwrap();
        assert_eq!(resolved, PathBuf::from("/opt/morpheus/bin/morpheus"));
        assert!(
            !resolved.display().to_string().contains(" (deleted)"),
            "install path must never retain (deleted): {}",
            resolved.display()
        );

        let deleted_target = PathBuf::from("/work/morpheus/target/release/morpheus (deleted)");
        let resolved_from_target =
            resolve_install_path_from(None, Some(deleted_target.clone()), Some(home.clone()))
                .unwrap();
        assert_eq!(
            resolved_from_target,
            home.join(".local").join("bin").join(executable_name())
        );

        let resolved_no_home = resolve_install_path_from(None, Some(deleted_target), None).unwrap();
        assert_eq!(
            resolved_no_home,
            PathBuf::from("/work/morpheus/target/release/morpheus")
        );
    }
}
