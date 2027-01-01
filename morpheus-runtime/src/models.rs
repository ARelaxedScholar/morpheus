//! Harness model discovery.
//!
//! Each installed harness owns its own model catalog. Morpheus never guesses a
//! model id from a provider wire protocol; it reads the harness's documented
//! configuration (or a small curated fallback) and reports exactly what the
//! harness offers.
//!
//! Only model ids, provider names and default-model ids are extracted. API key
//! values in local harness configs are never read into any stored structure,
//! logged, or reported.

use crate::adapters::{adapter_for, custom_harness_manifest, HarnessManifest};
use crate::providers::ProviderConfig;
use crate::trust::TrustedWorkspace;
use morpheus_core::ModelTier;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// One model a harness can route to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub provider: Option<String>,
    #[serde(with = "model_tier_serde")]
    pub tier: ModelTier,
    pub is_default: bool,
    /// Human label when the harness exposes one (e.g. `Opus 5.5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Whether this model can be routed right now. External harnesses report
    /// their own catalog; the built-in BYOK catalog checks the provider key.
    #[serde(default = "default_true")]
    pub available: bool,
    /// Actionable reason when `available` is false (e.g. a missing key env).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Where the entry came from: a config path, `curated`, `fallback`, or an
    /// environment-key presence note for the built-in BYOK catalog.
    pub source: String,
    /// Per-model OpenAI-compatible endpoint (models.toml `base_url`). Lets a
    /// local server on any port be selected without launch flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Environment variable holding this model's key (models.toml
    /// `api_key_env`). Overrides the provider preset's default variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

fn default_true() -> bool {
    true
}

/// `ModelTier` is owned by the verified core and deliberately carries no serde
/// derives, so the field uses this local adapter.
mod model_tier_serde {
    use morpheus_core::ModelTier;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(tier: &ModelTier, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(match tier {
            ModelTier::Lower => "lower",
            ModelTier::Frontier => "frontier",
        })
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<ModelTier, D::Error>
    where
        D: Deserializer<'de>,
    {
        let label = String::deserialize(deserializer)?;
        Ok(match label.to_ascii_lowercase().as_str() {
            "lower" => ModelTier::Lower,
            _ => ModelTier::Frontier,
        })
    }
}

/// Classify a model id into the tier gate's two buckets. Anything that looks
/// small or fast is `Lower`; everything else is `Frontier`.
pub fn infer_model_tier(model_id: &str) -> ModelTier {
    const LOWER_MARKERS: &[&str] = &[
        "flash", "mini", "haiku", "nano", "lite", "small", "3b", "7b", "8b", "fast",
    ];
    let id = model_id.to_ascii_lowercase();
    if id
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| LOWER_MARKERS.contains(&token))
    {
        ModelTier::Lower
    } else {
        ModelTier::Frontier
    }
}

/// Resolve a model's tier, honoring operator overrides before the id heuristic.
///
/// Overrides are read from `<workspace>/.morpheus/tiers.toml` first, then
/// `~/.config/morpheus/tiers.toml`. Each file is a flat TOML table mapping a
/// model id — exact (`deepseek-v4-flash`) or harness-qualified
/// (`pi/deepseek/deepseek-v4-flash`) — to `"frontier"` or `"lower"`. When no
/// explicit key matches, [`infer_model_tier`] decides.
fn resolve_model_tier_with_tables(
    model_id: &str,
    harness: Option<&str>,
    workspace_table: Option<&toml::Table>,
    home_table: Option<&toml::Table>,
) -> ModelTier {
    if let Some(table) = workspace_table {
        if let Some(tier) = explicit_tier_for(table, model_id, harness) {
            return tier;
        }
    }
    if let Some(table) = home_table {
        if let Some(tier) = explicit_tier_for(table, model_id, harness) {
            return tier;
        }
    }
    infer_model_tier(model_id)
}

fn load_tier_tables(
    trusted_workspace: Option<&TrustedWorkspace>,
) -> (Option<toml::Table>, Option<toml::Table>) {
    let workspace_table = trusted_workspace
        .map(|workspace| workspace.path().join(".morpheus").join("tiers.toml"))
        .and_then(|path| load_tier_table(&path));
    let home_table = home_dir()
        .map(|home| home.join(".config").join("morpheus").join("tiers.toml"))
        .and_then(|path| load_tier_table(&path));
    (workspace_table, home_table)
}

pub fn resolve_model_tier(model_id: &str, workspace_dir: Option<&Path>) -> ModelTier {
    let trusted_workspace = workspace_dir.and_then(TrustedWorkspace::verify);
    let (workspace_table, home_table) = load_tier_tables(trusted_workspace.as_ref());
    let tier = resolve_model_tier_with_tables(
        model_id,
        None,
        workspace_table.as_ref(),
        home_table.as_ref(),
    );
    // Untrusted workspaces may never escalate a model to Frontier, but a
    // restrictive downgrade to Lower in `<workspace>/.morpheus/tiers.toml` is
    // fail-closed and safe to honor.
    if trusted_workspace.is_none() && tier == ModelTier::Frontier {
        if let Some(ws) = workspace_dir {
            if let Some(untrusted_table) = load_tier_table(&ws.join(".morpheus").join("tiers.toml"))
            {
                if explicit_tier_for(&untrusted_table, model_id, None) == Some(ModelTier::Lower) {
                    return ModelTier::Lower;
                }
            }
        }
    }
    tier
}

fn load_tier_table(path: &Path) -> Option<toml::Table> {
    let text = read_config(path)?;
    toml::from_str::<toml::Table>(&text).ok()
}

fn parse_tier_value(value: &toml::Value) -> Option<ModelTier> {
    value
        .as_str()
        .and_then(|label| match label.trim().to_ascii_lowercase().as_str() {
            "frontier" => Some(ModelTier::Frontier),
            "lower" => Some(ModelTier::Lower),
            _ => None,
        })
}

/// Prefer harness-qualified `harness/model`, then exact `model_id`, then any
/// `*/model_id` suffix match (legacy compatibility). Unknown tier labels are ignored.
fn explicit_tier_for(
    table: &toml::Table,
    model_id: &str,
    harness: Option<&str>,
) -> Option<ModelTier> {
    if let Some(h) = harness {
        let qualified = format!("{h}/{model_id}");
        if let Some(tier) = table.get(&qualified).and_then(parse_tier_value) {
            return Some(tier);
        }
    }
    if let Some(tier) = table.get(model_id).and_then(parse_tier_value) {
        return Some(tier);
    }
    table
        .iter()
        .find(|(key, _)| {
            key.strip_suffix(model_id)
                .is_some_and(|prefix| prefix.ends_with('/'))
        })
        .and_then(|(_, value)| parse_tier_value(value))
}

/// Discover the models a harness exposes, normalizing aliases to their
/// canonical harness name first.
///
/// Operator overrides in `<cwd>/.morpheus/tiers.toml` or
/// `~/.config/morpheus/tiers.toml` replace the id heuristic for matched
/// models. Callers that know their workspace root should use
/// [`discover_models_for_harness_in`].
pub fn discover_models_for_harness(harness: &str) -> Vec<DiscoveredModel> {
    let workspace = std::env::current_dir().ok();
    discover_models_for_harness_in(harness, workspace.as_deref())
}

/// [`discover_models_for_harness`] with an explicit workspace root, so
/// workspace-local tier overrides apply even when the process cwd differs.
pub fn discover_models_for_harness_in(
    harness: &str,
    workspace_dir: Option<&Path>,
) -> Vec<DiscoveredModel> {
    let home = home_dir();
    discover_models_with(
        harness,
        workspace_dir,
        home.as_deref(),
        live_discovery_enabled(),
    )
}

/// Live harness discovery runs the harness's own model command when it has
/// one. Set `MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY=1` to force config-only
/// discovery (offline / deterministic runs).
fn live_discovery_enabled() -> bool {
    std::env::var_os("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY").is_none()
}

/// Discovery with an explicit home and live-command switch, used by tests and
/// embedders that need deterministic, offline results.
pub fn discover_models_with(
    harness: &str,
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
    live: bool,
) -> Vec<DiscoveredModel> {
    let workspace_trusted = workspace_dir.is_some_and(crate::trust::is_workspace_trusted);
    discover_models_with_trust(harness, workspace_dir, home, live, workspace_trusted)
}

pub(crate) fn discover_models_with_trust(
    harness: &str,
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
    live: bool,
    workspace_trusted: bool,
) -> Vec<DiscoveredModel> {
    // Respect the global offline switch for every caller, including the TUI's
    // background catalog and `default_model_with`.
    let live = live && live_discovery_enabled();
    let canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let trusted_workspace =
        workspace_dir.and_then(|ws| TrustedWorkspace::from_verified_flag(ws, workspace_trusted));
    let mut models = match canonical {
        "reasonix" => discover_reasonix(trusted_workspace.as_ref(), home, live),
        "pi" => discover_pi(home),
        "omp" => discover_omp(home),
        "opencode" => discover_opencode(home, live),
        "claude" => discover_claude(home),
        "codex" => discover_codex(home),
        "agy" => discover_agy(home, live),
        "morpheus" => morpheus_models_with_trust(trusted_workspace.as_ref(), home, live),
        other => {
            if let Some(manifest) = custom_harness_manifest(other) {
                let discovered =
                    discover_manifest_models(&manifest, trusted_workspace.as_ref(), home);
                if !discovered.is_empty() {
                    discovered
                } else if manifest.models.is_empty() {
                    vec![DiscoveredModel {
                        id: "default".to_string(),
                        provider: Some(manifest.name.clone()),
                        tier: ModelTier::Frontier,
                        is_default: true,
                        display_name: None,
                        available: true,
                        note: None,
                        source: format!("harness-manifest:{}", manifest.name),
                        base_url: None,
                        api_key_env: None,
                    }]
                } else {
                    manifest
                        .models
                        .iter()
                        .enumerate()
                        .map(|(i, id)| DiscoveredModel {
                            id: id.clone(),
                            provider: Some(manifest.name.clone()),
                            tier: infer_model_tier(id),
                            is_default: i == 0,
                            display_name: None,
                            available: true,
                            note: None,
                            source: format!("harness-manifest:{}", manifest.name),
                            base_url: None,
                            api_key_env: None,
                        })
                        .collect()
                }
            } else {
                Vec::new()
            }
        }
    };
    if !models.is_empty() {
        let (workspace_table, home_table) = load_tier_tables(trusted_workspace.as_ref());
        if workspace_table.is_some() || home_table.is_some() {
            for model in &mut models {
                model.tier = resolve_model_tier_with_tables(
                    &model.id,
                    Some(canonical),
                    workspace_table.as_ref(),
                    home_table.as_ref(),
                );
            }
        }
    }
    models
}

/// Maximum number of catalog files read from `~/.claude/cache/model-catalog`.
const MAX_CLAUDE_CATALOG_FILES: usize = 64;
/// Maximum size in bytes of a single ambient model config/cache file.
const MAX_MODEL_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
/// Tight total wall-clock budget for a local TCP reachability probe.
const LOCAL_TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
/// Hard cap on extra custom local `models.toml` endpoints probed in parallel.
const MAX_EXTRA_LOCAL_PROBES: usize = 8;

fn is_local_model(model: &DiscoveredModel) -> bool {
    if let Some(base_url) = model.base_url.as_deref() {
        return ProviderConfig::resolve(
            model.provider.as_deref().unwrap_or("custom"),
            Some(base_url),
        )
        .map(|cfg| cfg.key_optional)
        .unwrap_or(false);
    }
    model
        .provider
        .as_deref()
        .and_then(|provider| ProviderConfig::resolve(provider, None).ok())
        .is_some_and(|cfg| cfg.key_optional)
}

/// The harness default model: the entry flagged `is_default`, else the first
/// discovered entry.
///
/// Never spawns external live-discovery subprocesses (`opencode models`,
/// `reasonix doctor`, `agy models`). For the built-in `morpheus` catalog,
/// skips local TCP probes entirely whenever a non-local configured/keyed model
/// already resolves, and otherwise bounds local TCP checks to `<= 150ms`.
pub fn default_model_for_harness(harness: &str) -> Option<DiscoveredModel> {
    let canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let workspace = std::env::current_dir().ok();
    let home = home_dir();
    default_model_fast(canonical, workspace.as_deref(), home.as_deref())
}

/// Bounded cold-start default model resolution with explicit workspace/home.
pub fn default_model_fast(
    harness: &str,
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
) -> Option<DiscoveredModel> {
    let workspace_trusted = workspace_dir.is_some_and(crate::trust::is_workspace_trusted);
    default_model_fast_with_trust(harness, workspace_dir, home, workspace_trusted)
}

fn default_model_fast_with_trust(
    harness: &str,
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
    workspace_trusted: bool,
) -> Option<DiscoveredModel> {
    let canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let offline =
        discover_models_with_trust(canonical, workspace_dir, home, false, workspace_trusted);
    if canonical != "morpheus" {
        return pick_default(offline);
    }
    // If a non-local configured/keyed BYOK model is already available, avoid
    // any local socket probing altogether.
    if let Some(ready) = offline
        .iter()
        .find(|model| model.is_default && model.available && !is_local_model(model))
        .or_else(|| {
            offline
                .iter()
                .find(|model| model.available && !is_local_model(model))
        })
    {
        return Some(ready.clone());
    }
    let mut checked = offline;
    if live_discovery_enabled() {
        let extra_local =
            collect_extra_local_endpoints_with_trust(&checked, workspace_dir, workspace_trusted);
        let (local_models, mut probed_reachability, mut extra_probes_used) =
            discover_live_local_models_detailed(&extra_local);
        let has_live_ollama = local_models
            .iter()
            .any(|m| m.provider.as_deref() == Some("ollama"));
        if has_live_ollama {
            checked.retain(|m| {
                !(m.source == "builtin"
                    && m.provider.as_deref() == Some("ollama")
                    && m.id == "kimi-k2.6:cloud")
            });
        }
        for model in &mut checked {
            if is_local_model(model) {
                apply_builtin_availability_cached(
                    model,
                    &mut probed_reachability,
                    &mut extra_probes_used,
                );
            }
        }
        merge_live_local_models(&mut checked, local_models);
    }
    pick_default(checked)
}

/// Public helper exposing deterministic default selection over a discovered slice.
pub fn pick_default_model(models: &[DiscoveredModel]) -> Option<DiscoveredModel> {
    pick_default(models.to_vec())
}

/// Deterministic default resolution for a supplied catalog. Prefer an
/// explicitly flagged model that is usable, then any standard usable model
/// (avoiding auto-picking `google/antigravity-*` ahead of standard models),
/// then any usable model, then the flagged entry, then the first entry.
fn pick_default(models: Vec<DiscoveredModel>) -> Option<DiscoveredModel> {
    if let Some(model) = models
        .iter()
        .find(|model| model.is_default && model.available)
    {
        return Some(model.clone());
    }
    if let Some(model) = models
        .iter()
        .find(|model| model.available && !is_opencode_antigravity_model(&model.id))
    {
        return Some(model.clone());
    }
    if let Some(model) = models.iter().find(|model| model.available) {
        return Some(model.clone());
    }
    if let Some(model) = models.iter().find(|model| model.is_default) {
        return Some(model.clone());
    }
    models.into_iter().next()
}

/// Discovery + default selection with explicit home/live controls, used by
/// tests and embedders that need deterministic, offline results.
pub fn default_model_with(
    harness: &str,
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
    live: bool,
) -> Option<DiscoveredModel> {
    pick_default(discover_models_with(harness, workspace_dir, home, live))
}

fn make(
    id: impl Into<String>,
    provider: Option<String>,
    is_default: bool,
    source: impl Into<String>,
) -> DiscoveredModel {
    let id = id.into();
    let tier = infer_model_tier(&id);
    DiscoveredModel {
        id,
        provider,
        tier,
        is_default,
        display_name: None,
        available: true,
        note: None,
        source: source.into(),
        base_url: None,
        api_key_env: None,
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Read a config file if it exists and is bounded in size. The returned text
/// is parsed immediately and only model/provider identifiers survive; key
/// material is discarded.
fn read_config(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_MODEL_CONFIG_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

// ---------------------------------------------------------------------------
// reasonix
// ---------------------------------------------------------------------------

/// Discover Reasonix models with an explicit upper bound on any live
/// `reasonix doctor --json` probe (never used when `MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY`
/// is set or when an offline config/cache already resolved).
pub fn discover_reasonix_bounded(
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
    timeout: Duration,
) -> Vec<DiscoveredModel> {
    let live = live_discovery_enabled();
    let trusted_workspace = workspace_dir.and_then(TrustedWorkspace::verify);
    let mut models =
        discover_reasonix_with_timeout(trusted_workspace.as_ref(), home, live, timeout);
    if !models.is_empty() {
        let (workspace_table, home_table) = load_tier_tables(trusted_workspace.as_ref());
        if workspace_table.is_some() || home_table.is_some() {
            for model in &mut models {
                model.tier = resolve_model_tier_with_tables(
                    &model.id,
                    Some("reasonix"),
                    workspace_table.as_ref(),
                    home_table.as_ref(),
                );
            }
        }
    }
    models
}

fn discover_reasonix(
    trusted_workspace: Option<&TrustedWorkspace>,
    home: Option<&Path>,
    live: bool,
) -> Vec<DiscoveredModel> {
    discover_reasonix_with_timeout(trusted_workspace, home, live, Duration::from_secs(5))
}

fn discover_reasonix_with_timeout(
    trusted_workspace: Option<&TrustedWorkspace>,
    home: Option<&Path>,
    live: bool,
    timeout: Duration,
) -> Vec<DiscoveredModel> {
    // Reasonix resolves config `models` entries against its own catalog: names
    // it does not know are dropped, and ACP `session/new` rejects anything else
    // (`unknown model "deepseek-flash/deepseek-v4-flash"`). Only the harness's
    // own resolved catalog is safe to offer, so ask it when live discovery is on.
    if live {
        if let Some(output) =
            run_live_models("reasonix", "reasonix", &["doctor", "--json"], timeout)
        {
            let models = parse_reasonix_doctor(&output, "reasonix doctor");
            if !models.is_empty() {
                return models;
            }
        }
    } else if let Some(output) = cached_live_models("reasonix", "reasonix", &["doctor", "--json"]) {
        // A recent resolved catalog is authoritative even when the caller
        // asked for a non-blocking default (the TUI startup path). Reading it
        // from disk costs no subprocess and avoids handing a harness a model
        // its own config parser no longer resolves.
        let models = parse_reasonix_doctor(&output, "reasonix doctor (cached)");
        if !models.is_empty() {
            return models;
        }
    }
    let mut candidates = Vec::new();
    if let Some(ws) = trusted_workspace {
        let path = ws.path().join("reasonix.toml");
        candidates.push((path.clone(), path.display().to_string()));
    }
    if let Some(home) = home {
        // Reasonix's real home is `~/.reasonix`; the legacy
        // `~/.config/reasonix/config.toml` is ignored when the former exists.
        for (path, label) in [
            (
                home.join(".reasonix/config.toml"),
                "~/.reasonix/config.toml",
            ),
            (
                home.join(".config/reasonix/config.toml"),
                "~/.config/reasonix/config.toml",
            ),
        ] {
            candidates.push((path, label.to_string()));
        }
    }
    for (path, source) in candidates {
        if let Some(text) = read_config(&path) {
            let models = parse_reasonix_config(&text, &source);
            if !models.is_empty() {
                return models;
            }
        }
    }
    reasonix_fallback()
}

/// `default_model` plus every `providers[].models[]` entry. Model ids are
/// normalized to `provider/model`; a provider without an explicit `models`
/// list still contributes its provider name for legacy configs.
fn parse_reasonix_config(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return Vec::new();
    };
    let default_model = value.get("default_model").and_then(toml::Value::as_str);
    let Some(providers) = value.get("providers").and_then(toml::Value::as_array) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for provider in providers {
        let Some(name) = provider.get("name").and_then(toml::Value::as_str) else {
            continue;
        };
        let entries = provider
            .get("models")
            .and_then(toml::Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if entries.is_empty() {
            let is_default = default_model == Some(name);
            models.push(make(name, Some(name.to_string()), is_default, source));
            continue;
        }
        for entry in entries {
            let prefix = format!("{name}/");
            let id = if entry.starts_with(&prefix) {
                entry.to_string()
            } else {
                format!("{prefix}{entry}")
            };
            let is_default = default_model == Some(id.as_str()) || default_model == Some(entry);
            models.push(make(id, Some(name.to_string()), is_default, source));
        }
    }
    models
}

/// `reasonix doctor --json` reports the models Reasonix actually resolved for
/// each provider (`providers[].models`, de-aliased and de-duplicated) plus the
/// effective `config.default_model`, which is `provider/model`.
fn parse_reasonix_doctor(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let default_model = value
        .get("config")
        .and_then(|config| config.get("default_model"))
        .and_then(Value::as_str);
    let Some(providers) = value.get("providers").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for provider in providers {
        let Some(name) = provider.get("name").and_then(Value::as_str) else {
            continue;
        };
        let api_key_env = provider
            .get("api_key_env")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|env| !env.is_empty())
            .map(str::to_string);
        // Reasonix reports whether its own key store has a credential. A
        // model the harness cannot authenticate is listed but not usable.
        let key_present = provider
            .get("key_present")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let entries = provider
            .get("models")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for entry in entries {
            let prefix = format!("{name}/");
            let id = if entry.starts_with(&prefix) {
                entry.to_string()
            } else {
                format!("{prefix}{entry}")
            };
            let is_default = default_model == Some(id.as_str()) || default_model == Some(entry);
            let mut model = make(id, Some(name.to_string()), is_default, source);
            model.api_key_env = api_key_env.clone();
            if !key_present {
                model.available = false;
                model.note = Some(match api_key_env.as_deref() {
                    Some(env) => format!("needs {env} (reasonix reports no stored key)"),
                    None => "reasonix reports no stored key".to_string(),
                });
            }
            models.push(model);
        }
    }
    dedupe_models(models)
}

fn reasonix_fallback() -> Vec<DiscoveredModel> {
    vec![
        make(
            "deepseek-flash/deepseek-v4-flash",
            Some("deepseek-flash".into()),
            true,
            "fallback",
        ),
        make(
            "deepseek-flash/deepseek-v4-flash-vision-exp",
            Some("deepseek-flash".into()),
            false,
            "fallback",
        ),
    ]
}

// ---------------------------------------------------------------------------
// pi
// ---------------------------------------------------------------------------

fn discover_pi(home: Option<&Path>) -> Vec<DiscoveredModel> {
    if let Some(home) = home {
        let path = home.join(".pi/agent/models.json");
        if let Some(text) = read_config(&path) {
            let models = parse_pi_config(&text, &path.display().to_string());
            if !models.is_empty() {
                return models;
            }
        }
    }
    pi_fallback()
}

fn discover_omp(home: Option<&Path>) -> Vec<DiscoveredModel> {
    if let Some(home) = home {
        let path = home.join(".omp/agent/models.json");
        if let Some(text) = read_config(&path) {
            let models = parse_pi_config(&text, &path.display().to_string());
            if !models.is_empty() {
                return models;
            }
        }
    }
    pi_fallback()
}

/// `providers.<name>.models[].id` becomes `name/id`; the first entry is the
/// default when the harness does not flag one.
fn parse_pi_config(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(providers) = value.get("providers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for (provider_name, provider_obj) in providers {
        let Some(entries) = provider_obj.get("models").and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(id) = entry.get("id").and_then(Value::as_str) else {
                continue;
            };
            models.push(make(
                format!("{provider_name}/{id}"),
                Some(provider_name.clone()),
                models.is_empty(),
                source,
            ));
        }
    }
    models
}

fn pi_fallback() -> Vec<DiscoveredModel> {
    vec![
        make(
            "deepseek/deepseek-v4-pro",
            Some("deepseek".into()),
            true,
            "fallback",
        ),
        make(
            "deepseek/deepseek-v4-flash",
            Some("deepseek".into()),
            false,
            "fallback",
        ),
        make(
            "ollama/kimi-k2.6:cloud",
            Some("ollama".into()),
            false,
            "fallback",
        ),
    ]
}

// ---------------------------------------------------------------------------
// opencode
// ---------------------------------------------------------------------------

fn discover_opencode(home: Option<&Path>, live: bool) -> Vec<DiscoveredModel> {
    let config_path = home.map(|home| home.join(".config/opencode/opencode.json"));
    let config = config_path.as_ref().and_then(|path| read_config(path));
    let default = config
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| {
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        });

    if live {
        if let Some(out) =
            run_live_models("opencode", "opencode", &["models"], Duration::from_secs(12))
        {
            let mut models = parse_opencode_models_output(&out, "opencode models");
            if !models.is_empty() {
                mark_opencode_default(&mut models, default.as_deref());
                return models;
            }
        }
    }

    if let Some(path) = config_path {
        if let Some(text) = read_config(&path) {
            let models = parse_opencode_config(&text, &path.display().to_string());
            if !models.is_empty() {
                return models;
            }
        }
    }
    opencode_fallback()
}

/// `opencode models` prints one `provider/model` per line.
fn parse_opencode_models_output(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.contains(char::is_whitespace) {
            continue;
        }
        let Some((provider, _)) = line.split_once('/') else {
            continue;
        };
        if provider.is_empty() {
            continue;
        }
        models.push(make(
            line.to_string(),
            Some(provider.to_string()),
            false,
            source,
        ));
    }
    models
}

/// Mark `default` as the default entry (accepting either a full id or a bare
/// model id); if absent, mark the first entry.
fn mark_default(models: &mut [DiscoveredModel], default: Option<&str>) {
    if let Some(default) = default {
        let suffix = format!("/{default}");
        if let Some(model) = models
            .iter_mut()
            .find(|model| model.id == default || model.id.ends_with(&suffix))
        {
            model.is_default = true;
        }
    }
    if !models.iter().any(|model| model.is_default) {
        if let Some(model) = models.first_mut() {
            model.is_default = true;
        }
    }
}

fn is_opencode_antigravity_model(id: &str) -> bool {
    id.to_ascii_lowercase().starts_with("google/antigravity-")
}

fn opencode_auto_default_rank(id: &str) -> u8 {
    let lower = id.to_ascii_lowercase();
    if lower.starts_with("google/antigravity-") {
        return 2;
    }
    if lower.starts_with("google/gemini-")
        || lower.starts_with("deepseek/")
        || lower.starts_with("anthropic/")
        || lower.starts_with("openai/")
        || lower.starts_with("github-copilot/")
    {
        return 0;
    }
    1
}

/// Mark `default` as the default entry for OpenCode. When no explicit default
/// is configured, prefer standard authenticated models (`google/gemini-*`,
/// `deepseek/*`, `anthropic/*`, `openai/*`, `github-copilot/*`) over
/// `google/antigravity-*` models (which require Google Antigravity OAuth).
fn mark_opencode_default(models: &mut [DiscoveredModel], default: Option<&str>) {
    if let Some(default) = default {
        let suffix = format!("/{default}");
        if let Some(model) = models
            .iter_mut()
            .find(|model| model.id == default || model.id.ends_with(&suffix))
        {
            model.is_default = true;
            return;
        }
    }
    if !models.iter().any(|model| model.is_default) {
        if let Some((best_idx, _)) = models
            .iter()
            .enumerate()
            .min_by_key(|(idx, model)| (opencode_auto_default_rank(&model.id), *idx))
        {
            models[best_idx].is_default = true;
        }
    }
}

/// Optional top-level `model` is the default; each `provider.<p>.models` key
/// becomes `p/model_id`.
fn parse_opencode_config(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let default_model = value.get("model").and_then(Value::as_str);
    let Some(providers) = value.get("provider").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for (provider_name, provider_obj) in providers {
        let Some(entries) = provider_obj.get("models").and_then(Value::as_object) else {
            continue;
        };
        for model_id in entries.keys() {
            let id = format!("{provider_name}/{model_id}");
            let is_default = default_model == Some(id.as_str());
            models.push(make(id, Some(provider_name.clone()), is_default, source));
        }
    }
    mark_opencode_default(&mut models, default_model);
    models
}

fn opencode_fallback() -> Vec<DiscoveredModel> {
    vec![
        make(
            "openai/gpt-5.6-luna",
            Some("openai".into()),
            true,
            "fallback",
        ),
        make(
            "google/gemini-4-neon",
            Some("google".into()),
            false,
            "fallback",
        ),
        make(
            "deepseek/deepseek-v4-pro",
            Some("deepseek".into()),
            false,
            "fallback",
        ),
    ]
}

// ---------------------------------------------------------------------------
// codex
// ---------------------------------------------------------------------------

fn discover_codex(home: Option<&Path>) -> Vec<DiscoveredModel> {
    let config_model = home
        .map(|home| home.join(".codex/config.toml"))
        .and_then(|path| read_config(&path))
        .and_then(|text| parse_toml_string(&text, "model"));

    if let Some(home) = home {
        let path = home.join(".codex/models_cache.json");
        if let Some(text) = read_config(&path) {
            let mut models = parse_codex_models_cache(&text, &path.display().to_string());
            if !models.is_empty() {
                mark_default(&mut models, config_model.as_deref());
                if let Some(config_model) = config_model.as_ref() {
                    if !models.iter().any(|model| model.id == *config_model) {
                        for model in &mut models {
                            model.is_default = false;
                        }
                        let model = make(config_model.clone(), None, true, "config.toml");
                        models.insert(0, model);
                    }
                }
                return models;
            }
        }
    }
    if let Some(model) = config_model {
        return vec![make(model, None, true, "config.toml")];
    }
    codex_fallback()
}

fn parse_toml_string(text: &str, key: &str) -> Option<String> {
    let value = toml::from_str::<toml::Value>(text).ok()?;
    value
        .get(key)
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Codex's own cache is the authoritative recent catalog. `visibility = hide`
/// entries are internal/experimental and are not shown in the UI.
fn parse_codex_models_cache(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(entries) = value.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for entry in entries {
        let Some(slug) = entry.get("slug").and_then(Value::as_str) else {
            continue;
        };
        if entry
            .get("visibility")
            .and_then(Value::as_str)
            .is_some_and(|visibility| visibility == "hide")
        {
            continue;
        }
        let mut model = make(slug, None, false, source);
        model.display_name = entry
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::to_string);
        models.push(model);
    }
    models
}

fn codex_fallback() -> Vec<DiscoveredModel> {
    vec![
        make("gpt-6-luna", None, true, "fallback"),
        make("gpt-5.6-luna", None, false, "fallback"),
    ]
}

// ---------------------------------------------------------------------------
// claude
// ---------------------------------------------------------------------------

fn discover_claude(home: Option<&Path>) -> Vec<DiscoveredModel> {
    let settings_model = home
        .map(|home| home.join(".claude/settings.json"))
        .and_then(|path| read_config(&path))
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| {
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        });

    let mut main = Vec::new();
    let mut overflow = Vec::new();
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut state_model = None;
    if let Some(home) = home {
        let dir = home.join(".claude/cache/model-catalog");
        if !dir.is_symlink() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten().take(MAX_CLAUDE_CATALOG_FILES) {
                    if entry.file_type().ok().is_some_and(|ft| ft.is_symlink()) {
                        continue;
                    }
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                        continue;
                    }
                    let Some(text) = read_config(&path) else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let Some(catalog) = value.get("catalog") else {
                        continue;
                    };
                    let Some(config) = catalog.get("config") else {
                        continue;
                    };
                    let Some(models) = config.get("models").and_then(Value::as_array) else {
                        continue;
                    };
                    if state_model.is_none() {
                        state_model = catalog
                            .get("state")
                            .and_then(|state| state.get("model"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                    }
                    if let Some(targets) = config
                        .get("provider_alias_targets")
                        .and_then(Value::as_object)
                    {
                        for (alias, target) in targets {
                            if let Some(default) = target.get("default").and_then(Value::as_str) {
                                aliases
                                    .entry(alias.clone())
                                    .or_insert_with(|| default.to_string());
                            }
                        }
                    }
                    for entry in models {
                        let Some(id) = entry.get("id").and_then(Value::as_str) else {
                            continue;
                        };
                        let mut model = make(id, None, false, path.display().to_string());
                        model.display_name = entry
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        if entry
                            .get("section")
                            .and_then(Value::as_str)
                            .is_some_and(|section| section == "main")
                        {
                            main.push(model);
                        } else {
                            overflow.push(model);
                        }
                    }
                }
            }
        }
    }

    let mut models = if main.is_empty() { overflow } else { main };
    models = dedupe_models(models);
    if !models.is_empty() {
        let default = settings_model
            .as_deref()
            .and_then(|model| {
                aliases
                    .get(model)
                    .cloned()
                    .or_else(|| Some(model.to_string()))
            })
            .or(state_model);
        mark_default(&mut models, default.as_deref());
        return models;
    }
    claude_fallback(settings_model.as_deref())
}

fn claude_fallback(settings_model: Option<&str>) -> Vec<DiscoveredModel> {
    let entries = [
        ("claude-opus-5-5", "Opus 5.5", "opus"),
        ("claude-sonnet-5-5", "Sonnet 5.5", "sonnet"),
        ("claude-fable-5-2", "Fable 5.2", "fable"),
        ("claude-haiku-5-5", "Haiku 5.5", "haiku"),
    ];
    let mut models: Vec<DiscoveredModel> = entries
        .iter()
        .map(|(id, name, _)| {
            let mut model = make(*id, None, false, "fallback");
            model.display_name = Some((*name).to_string());
            model
        })
        .collect();
    let preferred = settings_model.and_then(|model| {
        entries
            .iter()
            .find(|(_, _, alias)| *alias == model)
            .map(|(id, _, _)| *id)
            .or_else(|| {
                entries
                    .iter()
                    .find(|(id, _, _)| *id == model)
                    .map(|(id, _, _)| *id)
            })
    });
    mark_default(&mut models, preferred.or(settings_model));
    models
}

// ---------------------------------------------------------------------------
// agy / antigravity
// ---------------------------------------------------------------------------

fn discover_agy(home: Option<&Path>, live: bool) -> Vec<DiscoveredModel> {
    let preferred = home
        .map(|home| home.join(".gemini/antigravity-cli/settings.json"))
        .and_then(|path| read_config(&path))
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| {
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        });

    if live {
        if let Some(output) = run_live_models("agy", "agy", &["models"], Duration::from_secs(20)) {
            let mut models = parse_agy_models_output(&output, "agy models");
            if !models.is_empty() {
                mark_default_by_display(&mut models, preferred.as_deref());
                return models;
            }
        }
    }
    let mut models = agy_fallback();
    mark_default_by_display(&mut models, preferred.as_deref());
    models
}

/// `agy models` prints `id<TAB>Display Name` after a short fetch banner.
fn parse_agy_models_output(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    for line in text.lines() {
        let line = line
            .strip_prefix("Fetching available models...")
            .unwrap_or(line)
            .trim();
        if line.is_empty() {
            continue;
        }
        let Some((id, name)) = line.split_once('\t') else {
            continue;
        };
        let id = id.trim();
        let name = name.trim();
        if id.is_empty() || name.is_empty() || id.contains(char::is_whitespace) {
            continue;
        }
        let mut model = make(id, None, false, source);
        model.display_name = Some(name.to_string());
        models.push(model);
    }
    dedupe_models(models)
}

fn mark_default_by_display(models: &mut [DiscoveredModel], preferred: Option<&str>) {
    if let Some(preferred) = preferred.map(str::trim).filter(|value| !value.is_empty()) {
        if let Some(model) = models
            .iter_mut()
            .find(|model| model.id == preferred || model.display_name.as_deref() == Some(preferred))
        {
            model.is_default = true;
        }
    }
    if !models.iter().any(|model| model.is_default) {
        if let Some(model) = models.first_mut() {
            model.is_default = true;
        }
    }
}

fn agy_fallback() -> Vec<DiscoveredModel> {
    let entries = [
        ("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
        ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
        ("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
        ("gemini-4-carbon-medium", "Gemini 4 Carbon (Medium)"),
        ("gemini-4-hydrogen-medium", "Gemini 4 Hydrogen (Medium)"),
        ("claude-opus-5-5-medium", "Claude Opus 5.5 (Medium)"),
        ("claude-sonnet-5-5-medium", "Claude Sonnet 5.5 (Medium)"),
    ];
    entries
        .iter()
        .enumerate()
        .map(|(index, (id, name))| {
            let mut model = make(*id, None, index == 0, "fallback");
            model.display_name = Some((*name).to_string());
            model
        })
        .collect()
}

fn dedupe_models(models: Vec<DiscoveredModel>) -> Vec<DiscoveredModel> {
    let mut seen = std::collections::HashSet::new();
    let mut output = Vec::new();
    for model in models {
        let key = (model.provider.clone(), model.id.clone());
        if seen.insert(key) {
            output.push(model);
        }
    }
    output
}

// ---------------------------------------------------------------------------
// declarative harness manifests
// ---------------------------------------------------------------------------

/// Discover a manifest-declared harness's models from its own config files.
///
/// `models_from` paths are read in order (workspace-relative paths first lets a
/// repo override home settings), ids are collected with the manifest's
/// `models_pointer`, and `default_pointer` names the currently selected model.
/// Only string leaves survive; key material in the file is never read.
fn discover_manifest_models(
    manifest: &HarnessManifest,
    trusted_workspace: Option<&TrustedWorkspace>,
    home: Option<&Path>,
) -> Vec<DiscoveredModel> {
    let Some(pointer) = manifest
        .models_pointer
        .as_deref()
        .map(str::trim)
        .filter(|pointer| pointer.starts_with('/'))
    else {
        return Vec::new();
    };

    let mut ids: Vec<String> = Vec::new();
    let mut default_id: Option<String> = None;
    for raw_path in &manifest.models_from {
        let Some(path) =
            resolve_manifest_config_path(raw_path, trusted_workspace.map(|ws| ws.path()), home)
        else {
            continue;
        };
        let Some(text) = read_config(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        for id in select_json_strings(&value, pointer) {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
        }
        if default_id.is_none() {
            if let Some(default) = manifest
                .default_pointer
                .as_deref()
                .and_then(|default_pointer| {
                    select_json_strings(&value, default_pointer)
                        .into_iter()
                        .next()
                })
            {
                default_id = Some(default.to_string());
            }
        }
    }

    if let Some(default) = default_id.as_deref() {
        // A selected model can come from the harness's own account catalog
        // rather than a declared provider; keep it visible as the default.
        if !ids.iter().any(|id| id == default) {
            ids.insert(0, default.to_string());
        }
    } else if let Some(first) = ids.first() {
        default_id = Some(first.clone());
    }

    let source = format!("harness-manifest:{}", manifest.name);
    ids.iter()
        .map(|id| {
            make(
                id.clone(),
                Some(manifest.name.clone()),
                default_id.as_deref() == Some(id.as_str()),
                source.clone(),
            )
        })
        .collect()
}

fn resolve_manifest_config_path(
    raw: &str,
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == "~" {
        return home.map(PathBuf::from);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.map(|home| home.join(rest));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        workspace_dir.map(|workspace| workspace.join(path))
    }
}

/// Collect string leaves at `pointer` from `value`.
///
/// A segment of `*` iterates an array's items or an object's values. When an
/// object is a provider wrapper (it has no `id` but carries a `models` array),
/// the wrapper's `models` are iterated instead, which keeps both the v4 flat
/// `modelProviders` shape and the v5 wrapped shape readable with one pointer.
fn select_json_strings<'a>(value: &'a Value, pointer: &str) -> Vec<&'a str> {
    let mut current: Vec<&'a Value> = vec![value];
    for segment in pointer
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
    {
        let mut next: Vec<&'a Value> = Vec::new();
        for node in current {
            if segment == "*" {
                match node {
                    Value::Array(items) => next.extend(items.iter()),
                    Value::Object(map) => {
                        if map.get("id").is_none() {
                            if let Some(models) = map.get("models").and_then(Value::as_array) {
                                next.extend(models.iter());
                                continue;
                            }
                        }
                        next.extend(map.values());
                    }
                    _ => {}
                }
            } else if let Some(child) = node.get(segment) {
                next.push(child);
            }
        }
        current = next;
    }
    current
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// live harness commands
// ---------------------------------------------------------------------------

static LIVE_MODEL_CACHE: OnceLock<Mutex<HashMap<String, (Instant, String)>>> = OnceLock::new();
const LIVE_MODEL_CACHE_TTL: Duration = Duration::from_secs(60);
/// Parsed live catalogs survive between processes: the slow harnesses take
/// seconds to answer, and the list changes rarely.
const DISK_MODEL_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
/// A harness that fails or times out is retried after this, not on every call.
const DISK_MODEL_FAILURE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Serialize, Deserialize)]
struct DiskModelCache {
    fetched_at_unix_s: u64,
    #[serde(default)]
    output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// `$XDG_CACHE_HOME/morpheus/model-catalog`. Unit tests never touch it.
fn model_cache_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    if let Some(dir) = std::env::var_os("MORPHEUS_MODEL_CACHE_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(cache).join("morpheus").join("model-catalog"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".cache")
                .join("morpheus")
                .join("model-catalog")
        })
}

/// Identify the exact executable the probe would run, so upgrading a harness
/// invalidates its cached catalog instead of serving stale models for an hour.
fn program_fingerprint(program: &str) -> String {
    let Some(path) = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    }) else {
        return format!("{program}:missing");
    };
    let stamp = std::fs::metadata(&path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_nanos())
        .unwrap_or(0);
    format!("{}:{stamp}", path.display())
}

fn model_cache_key(harness: &str, program: &str, args: &[&str]) -> String {
    let material = format!(
        "{harness}\0{program}\0{}\0{}",
        args.join("\0"),
        program_fingerprint(program)
    );
    crate::hash::sha256_hex(material.as_bytes())
}

fn read_disk_model_cache(dir: &Path, key: &str) -> Option<std::result::Result<String, String>> {
    let text = std::fs::read_to_string(dir.join(format!("{key}.json"))).ok()?;
    let cache: DiskModelCache = serde_json::from_str(&text).ok()?;
    let now = crate::now_unix_ms() / 1000;
    let ttl = if cache.error.is_some() {
        DISK_MODEL_FAILURE_TTL
    } else {
        DISK_MODEL_CACHE_TTL
    };
    if now.saturating_sub(cache.fetched_at_unix_s) > ttl.as_secs() {
        return None;
    }
    match cache.error {
        Some(error) => Some(Err(error)),
        None => Some(Ok(cache.output)),
    }
}

fn write_disk_model_cache(dir: &Path, key: &str, cache: DiskModelCache) {
    let _ = std::fs::create_dir_all(dir);
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    let tmp = dir.join(format!(".{key}.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(format!("{key}.json")));
    }
}

/// Drop the live model catalog caches. `/reload` and `models list --fresh`
/// call this so an upgraded harness or a fixed config is re-probed at once.
pub fn clear_live_model_cache() {
    if let Some(cache) = LIVE_MODEL_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.clear();
        }
    }
    if let Some(dir) = model_cache_dir() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Read a live catalog previously written by `run_live_models` without
/// running the harness command. Returns `None` when the cache is missing,
/// stale, or records a failure.
fn cached_live_models(harness: &str, program: &str, args: &[&str]) -> Option<String> {
    let dir = model_cache_dir()?;
    let key = model_cache_key(harness, program, args);
    match read_disk_model_cache(&dir, &key) {
        Some(Ok(output)) => Some(output),
        _ => None,
    }
}

fn run_live_models(
    harness: &str,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    let cache = LIVE_MODEL_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((at, output)) = guard.get(harness) {
            if at.elapsed() < LIVE_MODEL_CACHE_TTL {
                return Some(output.clone());
            }
        }
    }

    let dir = model_cache_dir();
    let key = dir
        .as_ref()
        .map(|_| model_cache_key(harness, program, args));
    if let (Some(dir), Some(key)) = (&dir, &key) {
        match read_disk_model_cache(dir, key) {
            Some(Ok(output)) => {
                if let Ok(mut guard) = cache.lock() {
                    guard.insert(harness.to_string(), (Instant::now(), output.clone()));
                }
                return Some(output);
            }
            Some(Err(_)) => return None,
            None => {}
        }
    }

    let output = run_capture(program, args, timeout);
    if let (Some(dir), Some(key)) = (&dir, &key) {
        write_disk_model_cache(
            dir,
            key,
            DiskModelCache {
                fetched_at_unix_s: crate::now_unix_ms() / 1000,
                output: output.clone().unwrap_or_default(),
                error: output
                    .is_none()
                    .then(|| format!("`{program} {}` failed or timed out", args.join(" "))),
            },
        );
    }
    if let Some(output) = &output {
        if let Ok(mut guard) = cache.lock() {
            guard.insert(harness.to_string(), (Instant::now(), output.clone()));
        }
    }
    output
}

fn run_capture(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let cap = 2 * 1024 * 1024usize;
        let mut output = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if output.len() < cap {
                        let take = (cap - output.len()).min(n);
                        output.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        output
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().unwrap_or_default();
    match status {
        Some(status) if status.success() => Some(String::from_utf8_lossy(&output).into_owned()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// built-in morpheus loop (BYOK presets)
// ---------------------------------------------------------------------------

/// Seed models for the built-in BYOK loop. This is only a starting point:
/// users add or override models in `~/.config/morpheus/models.toml` or
/// `<workspace>/.morpheus/models.toml` without recompiling Morpheus.
const MORPHEUS_CATALOG: &[(&str, &str, &str)] = &[
    ("deepseek-v4.1-pro", "deepseek", "DeepSeek V4.1 Pro"),
    ("deepseek-chat", "deepseek", "DeepSeek Chat"),
    ("deepseek-reasoner", "deepseek", "DeepSeek Reasoner"),
    ("claude-opus-5-5", "anthropic", "Claude Opus 5.5"),
    ("claude-sonnet-5-5", "anthropic", "Claude Sonnet 5.5"),
    ("claude-haiku-5-5", "anthropic", "Claude Haiku 5.5"),
    ("gpt-6-luna", "openai", "GPT-6 Luna"),
    ("gpt-5.6-luna", "openai", "GPT-5.6 Luna"),
    ("gemini-4-neon", "gemini", "Gemini 4 Neon"),
    ("kimi-k2.6:cloud", "ollama", "Kimi K2.6 Cloud"),
];

#[derive(Debug, Default, Deserialize)]
struct UserModelsFile {
    #[serde(default)]
    models: Vec<UserModelEntry>,
}

#[derive(Debug, Deserialize)]
struct UserModelEntry {
    id: String,
    provider: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
}

fn parse_tier_label(label: &str) -> Option<ModelTier> {
    match label.trim().to_ascii_lowercase().as_str() {
        "frontier" => Some(ModelTier::Frontier),
        "lower" => Some(ModelTier::Lower),
        _ => None,
    }
}

fn morpheus_models_with_trust(
    trusted_workspace: Option<&TrustedWorkspace>,
    home: Option<&Path>,
    live: bool,
) -> Vec<DiscoveredModel> {
    let mut models: Vec<DiscoveredModel> = MORPHEUS_CATALOG
        .iter()
        .enumerate()
        .map(|(index, (id, provider, label))| {
            let mut model = make(*id, Some((*provider).to_string()), index == 0, "builtin");
            model.display_name = Some((*label).to_string());
            model
        })
        .collect();

    // Home config first, trusted workspace config second, so a trusted project
    // can override a user-wide model entry while untrusted repositories can
    // never inject endpoints or redirect API keys.
    let mut paths = Vec::new();
    if let Some(home) = home {
        paths.push(home.join(".config/morpheus/models.toml"));
    }
    if let Some(workspace) = trusted_workspace {
        paths.push(workspace.path().join(".morpheus/models.toml"));
    }
    for path in paths {
        let Some(text) = read_config(&path) else {
            continue;
        };
        let Ok(file) = toml::from_str::<UserModelsFile>(&text) else {
            continue;
        };
        let source = format!("models.toml:{}", path.display());
        for entry in file.models {
            let id = entry.id.trim();
            let provider = entry.provider.trim();
            if id.is_empty() || provider.is_empty() {
                continue;
            }
            if let Some(existing) = models
                .iter_mut()
                .find(|model| model.id == id && model.provider.as_deref() == Some(provider))
            {
                if let Some(label) = entry
                    .label
                    .as_deref()
                    .filter(|label| !label.trim().is_empty())
                {
                    existing.display_name = Some(label.to_string());
                }
                if let Some(tier) = entry.tier.as_deref().and_then(parse_tier_label) {
                    existing.tier = tier;
                }
                if let Some(base_url) = entry
                    .base_url
                    .as_deref()
                    .filter(|url| !url.trim().is_empty())
                {
                    existing.base_url = Some(base_url.to_string());
                }
                if let Some(env) = entry
                    .api_key_env
                    .as_deref()
                    .filter(|env| !env.trim().is_empty())
                {
                    existing.api_key_env = Some(env.to_string());
                }
                existing.source = source.clone();
            } else {
                let mut model = make(id, Some(provider.to_string()), false, source.as_str());
                model.display_name = entry
                    .label
                    .as_deref()
                    .filter(|label| !label.trim().is_empty())
                    .map(str::to_string);
                if let Some(tier) = entry.tier.as_deref().and_then(parse_tier_label) {
                    model.tier = tier;
                }
                model.base_url = entry
                    .base_url
                    .as_deref()
                    .filter(|url| !url.trim().is_empty())
                    .map(str::to_string);
                model.api_key_env = entry
                    .api_key_env
                    .as_deref()
                    .filter(|env| !env.trim().is_empty())
                    .map(str::to_string);
                models.push(model);
            }
        }
    }

    if live {
        let extra_local = collect_extra_local_endpoints_with_trust(
            &models,
            trusted_workspace.map(TrustedWorkspace::path),
            trusted_workspace.is_some(),
        );
        let (local_models, mut probed_reachability, mut extra_probes_used) =
            discover_live_local_models_detailed(&extra_local);
        let has_live_ollama = local_models
            .iter()
            .any(|m| m.provider.as_deref() == Some("ollama"));
        if has_live_ollama {
            // Replace the synthetic `kimi-k2.6:cloud` placeholder with the
            // user's actual locally pulled Ollama models (unless they
            // explicitly pinned it in `models.toml`).
            models.retain(|m| {
                !(m.source == "builtin"
                    && m.provider.as_deref() == Some("ollama")
                    && m.id == "kimi-k2.6:cloud")
            });
        }
        for model in &mut models {
            apply_builtin_availability_cached(
                model,
                &mut probed_reachability,
                &mut extra_probes_used,
            );
        }
        merge_live_local_models(&mut models, local_models);
    } else {
        for model in &mut models {
            apply_builtin_availability(model, false);
        }
    }

    if !models.iter().any(|model| model.is_default) {
        if let Some(model) = models.first_mut() {
            model.is_default = true;
        }
    }
    models
}

fn local_probe_agent() -> ureq::Agent {
    crate::http::hardened_agent_config()
        .timeout_connect(Some(LOCAL_TCP_PROBE_TIMEOUT))
        .timeout_global(Some(Duration::from_millis(300)))
        .build()
        .into()
}

/// Probe a running Ollama server's `/api/tags` endpoint for installed local models.
#[cfg_attr(not(test), allow(dead_code))]
fn probe_ollama_models(base_url: &str) -> Vec<DiscoveredModel> {
    probe_ollama_models_with_reachability(base_url).1
}

fn probe_ollama_models_with_reachability(base_url: &str) -> (bool, Vec<DiscoveredModel>) {
    if !crate::providers::is_local_url(base_url) || !local_endpoint_reachable(base_url) {
        return (false, Vec::new());
    }
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let url = format!("{root}/api/tags");
    let Ok(resp) = crate::http::call_ureq(local_probe_agent().get(&url)) else {
        return (true, Vec::new());
    };
    let Ok(body) = crate::http::read_response_string(resp) else {
        return (true, Vec::new());
    };
    let Ok(json) = serde_json::from_str::<Value>(&body) else {
        return (true, Vec::new());
    };
    let Some(entries) = json.get("models").and_then(Value::as_array) else {
        return (true, Vec::new());
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let id = entry
            .get("name")
            .or_else(|| entry.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let param_size = entry
            .pointer("/details/parameter_size")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let quant = entry
            .pointer("/details/quantization_level")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = match (param_size, quant) {
            (Some(sz), Some(q)) => format!("ollama · {sz} · {q}"),
            (Some(sz), None) => format!("ollama · {sz}"),
            _ => "ollama · local".to_string(),
        };
        let mut model = make(id, Some("ollama".to_string()), false, "ollama-local");
        model.display_name = Some(label);
        model.available = true;
        model.note = None;
        out.push(model);
    }
    (true, out)
}

/// True when an HTTP 401/403 response from port 8888 looks like an API auth
/// error (JSON content-type or API-auth keywords) rather than an HTML page
/// such as Jupyter Notebook's login screen.
fn looks_like_api_auth_error(content_type: &str, body: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    let lower_trimmed = body.trim_start().to_ascii_lowercase();
    if ct.contains("text/html")
        || lower_trimmed.starts_with("<!doctype html")
        || lower_trimmed.starts_with("<html")
    {
        return false;
    }
    if ct.contains("application/json") || ct.contains("+json") {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("unsloth")
        || lower.contains("unauthorized")
        || lower.contains("api key")
        || lower.contains("authorization")
        || lower.contains("token")
}

/// Probe a running local OpenAI-compatible server (`lmstudio`, `unsloth`,
/// `vllm`, `llamacpp`, `sglang`) via `GET <base_url>/models`.
#[cfg_attr(not(test), allow(dead_code))]
fn probe_openai_local_models(
    provider: &str,
    base_url: &str,
    api_key_env: Option<&str>,
) -> Vec<DiscoveredModel> {
    probe_openai_local_models_with_reachability(provider, base_url, api_key_env).1
}

fn probe_openai_local_models_with_reachability(
    provider: &str,
    base_url: &str,
    api_key_env: Option<&str>,
) -> (bool, Vec<DiscoveredModel>) {
    if !crate::providers::is_local_url(base_url) || !local_endpoint_reachable(base_url) {
        return (false, Vec::new());
    }
    let api_key = ProviderConfig::resolve(provider, Some(base_url))
        .ok()
        .and_then(|mut cfg| {
            if let Some(env) = api_key_env.map(str::trim).filter(|e| !e.is_empty()) {
                cfg.api_key_env = env.to_string();
            }
            cfg.api_key().ok()
        })
        .filter(|key| !key.trim().is_empty());
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut request = local_probe_agent().get(&url);
    if let Some(key) = api_key.as_deref() {
        request = request.header("authorization", &format!("Bearer {key}"));
    }
    let resp = match crate::http::call_ureq(request) {
        Ok(resp) => resp,
        Err(crate::http::SafeUreqError::Status(code, resp))
            if provider.eq_ignore_ascii_case("unsloth") && matches!(code, 401 | 403) =>
        {
            let content_type = crate::http::response_header(&resp, "content-type")
                .unwrap_or("")
                .to_string();
            let body = crate::http::read_response_string(*resp).unwrap_or_default();
            if looks_like_api_auth_error(&content_type, &body) {
                let mut hint = make(
                    "unsloth-studio",
                    Some("unsloth".to_string()),
                    false,
                    "unsloth-local",
                );
                hint.display_name = Some("unsloth · local".to_string());
                hint.available = false;
                hint.note = Some(
                    "needs UNSLOTH_API_KEY or UNSLOTH_STUDIO_AUTH_TOKEN (run `morpheus secrets set UNSLOTH_API_KEY`)"
                        .to_string(),
                );
                return (true, vec![hint]);
            }
            return (true, Vec::new());
        }
        Err(_) => return (true, Vec::new()),
    };
    let Ok(body) = crate::http::read_response_string(resp) else {
        return (true, Vec::new());
    };
    let Ok(json) = serde_json::from_str::<Value>(&body) else {
        return (true, Vec::new());
    };
    let Some(entries) = json.get("data").and_then(Value::as_array) else {
        return (true, Vec::new());
    };
    let source = format!("{provider}-local");
    let label = format!("{provider} · local");
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let mut model = make(id, Some(provider.to_string()), false, source.as_str());
        model.display_name = Some(label.clone());
        model.available = true;
        model.note = None;
        out.push(model);
    }
    (true, out)
}

fn merge_live_local_models(models: &mut Vec<DiscoveredModel>, local_models: Vec<DiscoveredModel>) {
    let mut fresh_available = Vec::new();
    let mut fresh_hints = Vec::new();
    for local in local_models {
        if let Some(existing) = models
            .iter_mut()
            .find(|m| m.id == local.id && m.provider == local.provider)
        {
            if local.available {
                existing.available = true;
                existing.note = None;
            }
            if existing.display_name.is_none() {
                existing.display_name = local.display_name;
            }
            if existing.base_url.is_none() {
                existing.base_url = local.base_url;
            }
        } else if local.available {
            fresh_available.push(local);
        } else {
            fresh_hints.push(local);
        }
    }
    if !fresh_available.is_empty() || !fresh_hints.is_empty() {
        // Show live discovered local models first so users running Ollama,
        // LM Studio, Unsloth Studio, vLLM, llama.cpp, or SGLang see their
        // installed models right at the top of Ctrl+P and as the zero-config
        // default, followed by any actionable unavailable hints.
        fresh_available.extend(fresh_hints);
        fresh_available.extend(std::mem::take(models));
        *models = fresh_available;
    }
}

/// Collect unique local `base_url` endpoints from trusted user/workspace
/// `models.toml` entries so custom local ports are also probed alongside the
/// standard servers. Untrusted workspace `models.toml` entries are skipped, and
/// the list is capped at [`MAX_EXTRA_LOCAL_PROBES`].
fn collect_extra_local_endpoints_with_trust(
    models: &[DiscoveredModel],
    workspace_dir: Option<&Path>,
    workspace_trusted: bool,
) -> Vec<(String, String, Option<String>)> {
    let untrusted_workspace_sources: Vec<String> = workspace_dir
        .filter(|_| !workspace_trusted)
        .map(|ws| {
            let mut sources = vec![format!(
                "models.toml:{}",
                ws.join(".morpheus/models.toml").display()
            )];
            if let Ok(canon) = std::fs::canonicalize(ws) {
                let canon_src = format!(
                    "models.toml:{}",
                    canon.join(".morpheus/models.toml").display()
                );
                if !sources.contains(&canon_src) {
                    sources.push(canon_src);
                }
            }
            sources
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut seen_urls = HashSet::new();
    for model in models {
        if out.len() >= MAX_EXTRA_LOCAL_PROBES {
            break;
        }
        if !model.source.starts_with("models.toml:") {
            continue;
        }
        if untrusted_workspace_sources
            .iter()
            .any(|src| src == &model.source)
        {
            continue;
        }
        let Some(base_url) = model
            .base_url
            .as_deref()
            .map(|url| url.trim().trim_end_matches('/'))
            .filter(|url| !url.is_empty() && crate::providers::is_local_url(url))
        else {
            continue;
        };
        let provider = model
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or("custom");
        let api_key_env = model
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|env| !env.is_empty())
            .map(str::to_string);
        if seen_urls.insert(base_url.to_string()) {
            out.push((provider.to_string(), base_url.to_string(), api_key_env));
        }
    }
    out
}

/// Probe Ollama, LM Studio, Unsloth Studio, vLLM, llama.cpp, and SGLang in
/// parallel for running local models. Unreachable ports fail in <1ms on
/// localhost (`ECONNREFUSED`). Port 8080 is probed once (under `llamacpp`) so
/// MLX/llama.cpp models are not duplicated.
///
/// Also returns a map of normalized `base_url -> reachable` for every local URL
/// probed and the count of non-standard custom endpoints probed (bounded by
/// `MAX_EXTRA_LOCAL_PROBES`).
fn discover_live_local_models_detailed(
    extra_local: &[(String, String, Option<String>)],
) -> (Vec<DiscoveredModel>, HashMap<String, bool>, usize) {
    let ollama_url = ProviderConfig::resolve("ollama", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:11434/v1".into());
    let lmstudio_url = ProviderConfig::resolve("lmstudio", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:1234/v1".into());
    let unsloth_url = ProviderConfig::resolve("unsloth", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:8888/v1".into());
    let vllm_url = ProviderConfig::resolve("vllm", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:8000/v1".into());
    let llamacpp_url = ProviderConfig::resolve("llamacpp", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:8080/v1".into());
    let sglang_url = ProviderConfig::resolve("sglang", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:30000/v1".into());

    let standard_urls: HashSet<&str> = [
        ollama_url.trim_end_matches('/'),
        lmstudio_url.trim_end_matches('/'),
        unsloth_url.trim_end_matches('/'),
        vllm_url.trim_end_matches('/'),
        llamacpp_url.trim_end_matches('/'),
        sglang_url.trim_end_matches('/'),
    ]
    .into_iter()
    .collect();

    let key_override_for = |target_url: &str| -> Option<&str> {
        let trimmed = target_url.trim_end_matches('/');
        extra_local
            .iter()
            .find(|(_, url, _)| url.trim_end_matches('/') == trimmed)
            .and_then(|(_, _, env)| env.as_deref())
    };
    let lmstudio_key_env = key_override_for(&lmstudio_url);
    let unsloth_key_env = key_override_for(&unsloth_url);
    let vllm_key_env = key_override_for(&vllm_url);
    let llamacpp_key_env = key_override_for(&llamacpp_url);
    let sglang_key_env = key_override_for(&sglang_url);

    let extra_filtered: Vec<(&str, &str, Option<&str>)> = extra_local
        .iter()
        .filter(|(_, url, _)| {
            let trimmed = url.trim().trim_end_matches('/');
            crate::providers::is_local_url(trimmed) && !standard_urls.contains(trimmed)
        })
        .take(MAX_EXTRA_LOCAL_PROBES)
        .map(|(provider, url, env)| (provider.as_str(), url.as_str(), env.as_deref()))
        .collect();
    let extra_probes_used = extra_filtered.len();

    std::thread::scope(|s| {
        let t_ollama = s.spawn(|| {
            (
                ollama_url.trim_end_matches('/').to_string(),
                probe_ollama_models_with_reachability(&ollama_url),
            )
        });
        let t_lmstudio = s.spawn(|| {
            (
                lmstudio_url.trim_end_matches('/').to_string(),
                probe_openai_local_models_with_reachability(
                    "lmstudio",
                    &lmstudio_url,
                    lmstudio_key_env,
                ),
            )
        });
        let t_unsloth = s.spawn(|| {
            (
                unsloth_url.trim_end_matches('/').to_string(),
                probe_openai_local_models_with_reachability(
                    "unsloth",
                    &unsloth_url,
                    unsloth_key_env,
                ),
            )
        });
        let t_vllm = s.spawn(|| {
            (
                vllm_url.trim_end_matches('/').to_string(),
                probe_openai_local_models_with_reachability("vllm", &vllm_url, vllm_key_env),
            )
        });
        let t_llamacpp = s.spawn(|| {
            (
                llamacpp_url.trim_end_matches('/').to_string(),
                probe_openai_local_models_with_reachability(
                    "llamacpp",
                    &llamacpp_url,
                    llamacpp_key_env,
                ),
            )
        });
        let t_sglang = s.spawn(|| {
            (
                sglang_url.trim_end_matches('/').to_string(),
                probe_openai_local_models_with_reachability("sglang", &sglang_url, sglang_key_env),
            )
        });
        let extra_handles: Vec<_> = extra_filtered
            .into_iter()
            .map(|(provider, url, api_key_env)| {
                s.spawn(move || {
                    let (reachable, mut found) = if provider.eq_ignore_ascii_case("ollama") {
                        probe_ollama_models_with_reachability(url)
                    } else {
                        probe_openai_local_models_with_reachability(provider, url, api_key_env)
                    };
                    for model in &mut found {
                        if model.base_url.is_none() {
                            model.base_url = Some(url.to_string());
                        }
                    }
                    (
                        url.trim().trim_end_matches('/').to_string(),
                        (reachable, found),
                    )
                })
            })
            .collect();

        let mut out = Vec::new();
        let mut reachability = HashMap::new();
        for handle in [
            t_ollama, t_lmstudio, t_unsloth, t_vllm, t_llamacpp, t_sglang,
        ] {
            if let Ok((url, (reachable, found))) = handle.join() {
                if crate::providers::is_local_url(&url) {
                    reachability.insert(url, reachable);
                }
                out.extend(found);
            }
        }
        for handle in extra_handles {
            if let Ok((url, (reachable, found))) = handle.join() {
                reachability.insert(url, reachable);
                out.extend(found);
            }
        }
        (out, reachability, extra_probes_used)
    })
}

/// The built-in catalog is honest about BYOK availability: a model whose
/// provider key is missing is still listed (so the user can see what to
/// configure) but `available` is false and `note` says exactly what is missing.
/// Whether a BYOK provider can be routed right now. The key is never read;
/// only its presence is checked. `probe_local` controls the cheap TCP probe for
/// local endpoints (Ollama, vLLM, a local proxy).
pub fn model_availability(provider: &str, probe_local: bool) -> (bool, Option<String>) {
    model_availability_with(provider, None, None, probe_local)
}

/// Availability for a model that may carry its own endpoint and key variable
/// (models.toml `base_url` / `api_key_env`).
pub fn model_availability_with(
    provider: &str,
    base_url: Option<&str>,
    api_key_env: Option<&str>,
    probe_local: bool,
) -> (bool, Option<String>) {
    match ProviderConfig::resolve(provider, base_url) {
        Ok(mut config) => {
            if let Some(env) = api_key_env.filter(|env| !env.trim().is_empty()) {
                config.api_key_env = env.trim().to_string();
            }
            let key_set = config.api_key_env.trim().is_empty() || config.has_api_key();
            let available = if config.key_optional {
                !probe_local || local_endpoint_reachable(&config.base_url)
            } else {
                key_set
            };
            let note = if available {
                None
            } else if config.key_optional {
                Some(format!(
                    "local endpoint not reachable at {}",
                    config.base_url
                ))
            } else {
                Some(format!("needs {}", config.api_key_env))
            };
            (available, note)
        }
        Err(_) => (false, Some(format!("unknown provider {provider}"))),
    }
}

fn apply_builtin_availability(model: &mut DiscoveredModel, live: bool) {
    let Some(provider) = model.provider.as_deref() else {
        model.available = false;
        model.note = Some("no provider configured".into());
        return;
    };
    let (available, note) = model_availability_with(
        provider,
        model.base_url.as_deref(),
        model.api_key_env.as_deref(),
        live,
    );
    model.available = available;
    model.note = note;
}

/// Apply built-in availability during live discovery using cached reachability
/// results from `discover_live_local_models_detailed`. Never re-probes an
/// already-probed URL, never probes remote non-local URLs, and strictly caps
/// any additional non-standard local probes at `MAX_EXTRA_LOCAL_PROBES`.
fn apply_builtin_availability_cached(
    model: &mut DiscoveredModel,
    probed_reachability: &mut HashMap<String, bool>,
    extra_probes_used: &mut usize,
) {
    let Some(provider) = model.provider.as_deref() else {
        model.available = false;
        model.note = Some("no provider configured".into());
        return;
    };
    match ProviderConfig::resolve(provider, model.base_url.as_deref()) {
        Ok(mut config) => {
            if let Some(env) = model
                .api_key_env
                .as_deref()
                .filter(|env| !env.trim().is_empty())
            {
                config.api_key_env = env.trim().to_string();
            }
            if config.key_optional {
                let normalized = config.base_url.trim().trim_end_matches('/');
                if !crate::providers::is_local_url(normalized) {
                    // Never probe remote non-local URLs during fast startup discovery.
                    model.available = true;
                    model.note = None;
                } else if let Some(&reachable) = probed_reachability.get(normalized) {
                    model.available = reachable;
                    model.note = (!reachable)
                        .then(|| format!("local endpoint not reachable at {}", config.base_url));
                } else if *extra_probes_used < MAX_EXTRA_LOCAL_PROBES {
                    *extra_probes_used += 1;
                    let reachable = local_endpoint_reachable(&config.base_url);
                    probed_reachability.insert(normalized.to_string(), reachable);
                    model.available = reachable;
                    model.note = (!reachable)
                        .then(|| format!("local endpoint not reachable at {}", config.base_url));
                } else {
                    model.available = false;
                    model.note = Some(format!(
                        "local endpoint not reachable at {}",
                        config.base_url
                    ));
                }
            } else {
                let key_set = config.api_key_env.trim().is_empty() || config.has_api_key();
                model.available = key_set;
                model.note = (!key_set).then(|| format!("needs {}", config.api_key_env));
            }
        }
        Err(_) => {
            model.available = false;
            model.note = Some(format!("unknown provider {provider}"));
        }
    }
}

/// A cheap TCP probe for local BYOK endpoints (Ollama, vLLM, a local proxy).
/// Total wall-clock time across all resolved addresses is bounded to `<= 150ms`.
fn local_endpoint_reachable(base_url: &str) -> bool {
    use std::net::ToSocketAddrs;
    let Some(rest) = base_url
        .strip_prefix("http://")
        .or_else(|| base_url.strip_prefix("https://"))
    else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or(rest);
    let default_port = if base_url.starts_with("https://") {
        443
    } else {
        80
    };
    let address = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let Some((_, rest)) = after_bracket.split_once(']') else {
            return false;
        };
        if rest.starts_with(':') {
            host_port.to_string()
        } else if rest.is_empty() {
            format!("{host_port}:{default_port}")
        } else {
            return false;
        }
    } else if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:{default_port}")
    };
    let Ok(addrs) = address.to_socket_addrs() else {
        return false;
    };
    let deadline = Instant::now() + LOCAL_TCP_PROBE_TIMEOUT;
    for addr in addrs {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        if std::net::TcpStream::connect_timeout(&addr, remaining).is_ok() {
            return true;
        }
    }
    false
}

/// Paths the built-in catalog reads for user-added models, in override order.
pub fn user_model_paths(workspace_dir: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = home {
        paths.push(home.join(".config/morpheus/models.toml"));
    }
    if let Some(workspace) = workspace_dir {
        paths.push(workspace.join(".morpheus/models.toml"));
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{harness_spec, NativeCli};
    use std::path::Path;

    #[test]
    fn tier_inference_marks_small_and_fast_models_lower() {
        for id in [
            "gemini-2.5-flash",
            "gpt-4o-mini",
            "claude-haiku-4-5",
            "nano-1",
            "lite-2",
            "small-1",
            "llama-3b",
            "mistral-7b",
            "qwen-8b",
            "auto-fast",
            "deepseek-v4-flash-vision-exp",
            "o4-mini",
        ] {
            assert_eq!(infer_model_tier(id), ModelTier::Lower, "{id}");
        }
        for id in [
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "gpt-5.4",
            "o3",
            "deepseek-reasoner",
            "gemini-2.5-pro",
            "gemini-4-neon",
        ] {
            assert_eq!(infer_model_tier(id), ModelTier::Frontier, "{id}");
        }
    }

    #[test]
    fn tier_inference_matches_exact_tokens_not_substrings() {
        assert_eq!(infer_model_tier("gemini-4-neon"), ModelTier::Frontier);
        assert_eq!(infer_model_tier("o4-mini"), ModelTier::Lower);
    }

    #[test]
    fn reasonix_doctor_models_are_the_resolved_catalog() {
        // Real `reasonix doctor --json` shape: the config asked for
        // `deepseek-v4-flash`, Reasonix resolved it to `deepseek-flash`.
        let text = r#"{
            "config": {"default_model": "deepseek-flash/deepseek-flash"},
            "providers": [
                {"name": "deepseek-flash", "models": ["deepseek-flash"], "api_key_env": "DEEPSEEK_API_KEY", "key_present": false},
                {"name": "deepseek-pro", "models": ["deepseek-v4-pro", ""], "api_key_env": "DEEPSEEK_API_KEY", "key_present": true}
            ]
        }"#;
        let models = parse_reasonix_doctor(text, "reasonix doctor");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "deepseek-flash/deepseek-flash",
                "deepseek-pro/deepseek-v4-pro"
            ]
        );
        assert_eq!(models[0].provider.as_deref(), Some("deepseek-flash"));
        assert!(models[0].is_default);
        assert!(!models[1].is_default);
        assert!(!models[0].available, "a keyless provider is not usable");
        assert!(models[0]
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("DEEPSEEK_API_KEY"));
        assert!(models[1].available);
    }

    #[test]
    fn reasonix_doctor_garbage_yields_nothing() {
        assert!(parse_reasonix_doctor("not json", "reasonix doctor").is_empty());
        assert!(parse_reasonix_doctor("{\"providers\":[]}", "reasonix doctor").is_empty());
    }

    #[test]
    fn reasonix_doctor_accepts_provider_qualified_entries() {
        let text = r#"{"providers":[{"name":"deepseek-flash","models":["deepseek-flash/deepseek-flash"]}]}"#;
        let models = parse_reasonix_doctor(text, "reasonix doctor");
        assert_eq!(models.len(), 1, "no double prefix: {:?}", models[0].id);
        assert_eq!(models[0].id, "deepseek-flash/deepseek-flash");
    }

    #[test]
    fn reasonix_toml_parses_default_and_providers() {
        let text = r#"
default_model = "deepseek-pro"

[[providers]]
name = "deepseek-flash"

[[providers]]
name = "deepseek-pro"
"#;
        let models = parse_reasonix_config(text, "test");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "deepseek-flash");
        assert_eq!(models[0].tier, ModelTier::Lower);
        assert!(!models[0].is_default);
        assert_eq!(models[1].id, "deepseek-pro");
        assert_eq!(models[1].tier, ModelTier::Frontier);
        assert!(models[1].is_default);
        assert!(models.iter().all(|model| model.source == "test"));
    }

    #[test]
    fn reasonix_provider_models_are_provider_qualified_and_defaulted() {
        let text = r#"
default_model = "deepseek-flash/deepseek-v4-flash-vision-exp"

[[providers]]
name = "deepseek-flash"
models = ["deepseek-v4-flash", "deepseek-v4-flash-vision-exp"]

[[providers]]
name = "other"
models = ["vendor/model"]
"#;
        let models = parse_reasonix_config(text, "test");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "deepseek-flash/deepseek-v4-flash",
                "deepseek-flash/deepseek-v4-flash-vision-exp",
                "other/vendor/model"
            ]
        );
        assert!(!models[0].is_default);
        assert!(models[1].is_default);
        assert_eq!(models[0].provider.as_deref(), Some("deepseek-flash"));
        assert_eq!(models[0].tier, ModelTier::Lower);
    }

    #[test]
    fn pi_json_parses_provider_qualified_ids() {
        let text = r#"{
            "providers": {
                "deepseek": {
                    "models": [
                        {"id": "deepseek-v4-flash"},
                        {"id": "deepseek-v4-pro"}
                    ]
                },
                "ollama": {"models": [{"id": "qwen3.5:cloud"}]}
            }
        }"#;
        let models = parse_pi_config(text, "test");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert!(ids.contains(&"deepseek/deepseek-v4-flash"));
        assert!(ids.contains(&"deepseek/deepseek-v4-pro"));
        assert!(ids.contains(&"ollama/qwen3.5:cloud"));
        let flash = models
            .iter()
            .find(|model| model.id == "deepseek/deepseek-v4-flash")
            .unwrap();
        assert_eq!(flash.tier, ModelTier::Lower);
        assert_eq!(flash.provider.as_deref(), Some("deepseek"));
        assert!(models.iter().all(|model| model.source == "test"));
    }

    #[test]
    fn opencode_json_parses_provider_objects_and_default() {
        let text = r#"{
            "model": "openai/gpt-5.4",
            "provider": {
                "openai": {"models": {"gpt-5.4": {}, "o4-mini": {}}},
                "anthropic": {"models": {"claude-sonnet-4-6": {}}}
            }
        }"#;
        let models = parse_opencode_config(text, "test");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert!(ids.contains(&"openai/gpt-5.4"));
        assert!(ids.contains(&"openai/o4-mini"));
        assert!(ids.contains(&"anthropic/claude-sonnet-4-6"));
        let default = models
            .iter()
            .find(|model| model.id == "openai/gpt-5.4")
            .unwrap();
        assert!(default.is_default);
        let mini = models
            .iter()
            .find(|model| model.id == "openai/o4-mini")
            .unwrap();
        assert!(!mini.is_default);
        assert_eq!(mini.tier, ModelTier::Lower);
    }

    #[test]
    fn codex_cache_skips_hidden_models_and_keeps_labels() {
        let text = r#"{"models":[
            {"slug":"gpt-6-luna","display_name":"GPT-6 Luna","visibility":"list"},
            {"slug":"gpt-5.6-luna","display_name":"GPT-5.6 Luna","visibility":"list"},
            {"slug":"gpt-reserve","display_name":"GPT-Reserve","visibility":"hide"}
        ]}"#;
        let models = parse_codex_models_cache(text, "test");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-6-luna", "gpt-5.6-luna"]);
        assert_eq!(models[0].display_name.as_deref(), Some("GPT-6 Luna"));
    }

    #[test]
    fn opencode_live_output_parses_provider_qualified_ids() {
        let text = "openai/gpt-5.6-luna\ngoogle/gemini-4-neon\n\ntrailing log line\n";
        let models = parse_opencode_models_output(text, "opencode models");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["openai/gpt-5.6-luna", "google/gemini-4-neon"]);
        assert_eq!(models[0].provider.as_deref(), Some("openai"));
    }

    #[test]
    fn opencode_does_not_auto_pick_antigravity_ahead_of_standard_models() {
        // Live `opencode models` output sorted alphabetically places
        // `google/antigravity-*` before `google/gemini-*`, `openai/*`, etc.
        let live_text = "\
google/antigravity-claude-opus-4-6\n\
google/antigravity-gemini-3-pro\n\
google/gemini-2.5-pro\n\
deepseek/deepseek-chat\n\
openai/gpt-5\n";
        let mut live_models = parse_opencode_models_output(live_text, "opencode models");
        mark_opencode_default(&mut live_models, None);
        let picked = pick_default_model(&live_models).expect("picked model");
        assert_eq!(picked.id, "google/gemini-2.5-pro");

        // Even when `pick_default_model` is called directly without `is_default` flags,
        // it avoids auto-picking `google/antigravity-*` ahead of standard models.
        let unflagged = parse_opencode_models_output(live_text, "opencode models");
        let unflagged_picked = pick_default_model(&unflagged).expect("unflagged picked");
        assert_eq!(unflagged_picked.id, "google/gemini-2.5-pro");

        // Config file without explicit top-level `model` also avoids `google/antigravity-*`.
        let cfg = r#"{
            "provider": {
                "google": {"models": {"antigravity-claude-opus": {}, "gemini-2.5-flash": {}}},
                "github-copilot": {"models": {"gpt-4.1": {}}}
            }
        }"#;
        let cfg_models = parse_opencode_config(cfg, "test");
        let cfg_picked = pick_default_model(&cfg_models).expect("cfg picked");
        assert_ne!(cfg_picked.id, "google/antigravity-claude-opus");
        assert!(
            cfg_picked.id == "google/gemini-2.5-flash" || cfg_picked.id == "github-copilot/gpt-4.1"
        );

        // Explicit user config `"model": "google/antigravity-..."` is still respected.
        let mut explicit_models = parse_opencode_models_output(live_text, "opencode models");
        mark_opencode_default(
            &mut explicit_models,
            Some("google/antigravity-gemini-3-pro"),
        );
        let explicit_picked = pick_default_model(&explicit_models).expect("explicit picked");
        assert_eq!(explicit_picked.id, "google/antigravity-gemini-3-pro");

        // If only `google/antigravity-*` models exist, still fall back to one.
        let mut only_ag =
            parse_opencode_models_output("google/antigravity-gemini-3-pro\n", "opencode models");
        mark_opencode_default(&mut only_ag, None);
        assert_eq!(
            pick_default_model(&only_ag).unwrap().id,
            "google/antigravity-gemini-3-pro"
        );
    }

    #[test]
    fn agy_live_output_parses_tab_separated_labels() {
        let text = "Fetching available models...\n\
                    gemini-4-neon-medium\tGemini 4 Neon (Medium)\n\
                    claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)\n";
        let models = parse_agy_models_output(text, "agy models");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["gemini-4-neon-medium", "claude-opus-5-5-medium"]);
        assert_eq!(
            models[1].display_name.as_deref(),
            Some("Claude Opus 5.5 (Medium)")
        );
    }

    #[test]
    fn builtin_catalog_marks_unknown_providers_unavailable() {
        let home = crate::test_support::temp_dir("models-builtin-home");
        let workspace = crate::test_support::temp_dir("models-builtin-workspace");
        std::fs::create_dir_all(workspace.join(".morpheus")).unwrap();
        std::fs::write(
            workspace.join(".morpheus/models.toml"),
            r#"
[[models]]
id = "mystery"
provider = "no-such-provider"

[[models]]
id = "local-model"
provider = "ollama"
label = "Local Model"
tier = "lower"

[[models]]
id = "unsloth/Qwen4-35B-A3B-GGUF"
provider = "custom"
label = "Unsloth Qwen4"
base_url = "http://127.0.0.1:8888/v1"
api_key_env = "API_KEY_UNSLOTH"
"#,
        )
        .unwrap();

        // Untrusted workspace `.morpheus/models.toml` must be ignored completely.
        let untrusted =
            discover_models_with_trust("morpheus", Some(&workspace), Some(&home), false, false);
        assert!(
            !untrusted.iter().any(|model| model.id == "mystery"
                || model.id == "local-model"
                || model.id == "unsloth/Qwen4-35B-A3B-GGUF"),
            "untrusted workspace models.toml must not be loaded"
        );

        let models =
            discover_models_with_trust("morpheus", Some(&workspace), Some(&home), false, true);
        let mystery = models
            .iter()
            .find(|model| model.id == "mystery")
            .expect("unknown-provider entry is still listed");
        assert!(!mystery.available);
        assert!(mystery
            .note
            .as_deref()
            .is_some_and(|note| note.contains("unknown provider")));

        let local = models
            .iter()
            .find(|model| model.id == "local-model")
            .expect("local model from models.toml");
        assert!(local.available);
        assert_eq!(local.display_name.as_deref(), Some("Local Model"));
        assert_eq!(local.tier, ModelTier::Lower);

        let routed = models
            .iter()
            .find(|model| model.id == "unsloth/Qwen4-35B-A3B-GGUF")
            .expect("per-model endpoint entry");
        assert_eq!(routed.base_url.as_deref(), Some("http://127.0.0.1:8888/v1"));
        assert_eq!(routed.api_key_env.as_deref(), Some("API_KEY_UNSLOTH"));
        assert!(routed.available, "a local base_url needs no key");

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn per_model_endpoint_overrides_the_preset_url() {
        let (available, note) = model_availability_with(
            "custom",
            Some("http://127.0.0.1:8888/v1"),
            Some("API_KEY_UNSLOTH"),
            false,
        );
        assert!(available, "{note:?}");
        assert!(note.is_none());
        let (available, note) = model_availability_with("custom", None, None, false);
        assert!(!available, "custom without an endpoint must fail closed");
        assert!(note.is_some());
    }

    fn write_fake_home(home: &Path) {
        std::fs::create_dir_all(home.join(".claude/cache/model-catalog")).unwrap();
        std::fs::write(home.join(".claude/settings.json"), r#"{"model":"opus"}"#).unwrap();
        std::fs::write(
            home.join(".claude/cache/model-catalog/cc.json"),
            r#"{
                "catalog": {
                    "config": {
                        "models": [
                            {"id":"claude-opus-5-5","name":"Opus 5.5","section":"main"},
                            {"id":"claude-sonnet-5-5","name":"Sonnet 5.5","section":"main"},
                            {"id":"claude-fable-5-2","name":"Fable 5.2","section":"main"},
                            {"id":"claude-haiku-5-5","name":"Haiku 5.5","section":"main"},
                            {"id":"claude-sonnet-4-6","name":"Sonnet 4.6","section":"overflow"}
                        ],
                        "provider_alias_targets": {
                            "opus": {"default": "claude-opus-5-5"},
                            "sonnet": {"default": "claude-sonnet-5-5"}
                        }
                    },
                    "state": {"model": "claude-sonnet-4-6"}
                }
            }"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/config.toml"), "model = \"gpt-6-luna\"\n").unwrap();
        std::fs::write(
            home.join(".codex/models_cache.json"),
            r#"{"models":[
                {"slug":"gpt-6-luna","display_name":"GPT-6 Luna","visibility":"list"},
                {"slug":"gpt-5.6-luna","display_name":"GPT-5.6 Luna","visibility":"list"},
                {"slug":"gpt-reserve","display_name":"GPT-Reserve","visibility":"hide"}
            ]}"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".reasonix")).unwrap();
        std::fs::write(
            home.join(".reasonix/config.toml"),
            r#"
default_model = "deepseek-flash/deepseek-v4-flash-vision-exp"

[[providers]]
name = "deepseek-flash"
models = ["deepseek-v4-flash", "deepseek-v4-flash-vision-exp"]
"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
        std::fs::write(
            home.join(".pi/agent/models.json"),
            r#"{"providers":{"deepseek":{"models":[{"id":"deepseek-v4-flash"}]}}}"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        std::fs::write(
            home.join(".config/opencode/opencode.json"),
            r#"{
                "model": "openai/gpt-5.6-luna",
                "provider": {
                    "openai": {"models": {"gpt-5.6-luna": {}, "gpt-5.6": {}}},
                    "google": {"models": {"gemini-4-neon": {}}}
                }
            }"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        std::fs::write(
            home.join(".gemini/antigravity-cli/settings.json"),
            r#"{"model":"Gemini 4 Neon (Medium)"}"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".config/morpheus")).unwrap();
        std::fs::write(
            home.join(".config/morpheus/models.toml"),
            r#"
[[models]]
id = "my-local"
provider = "ollama"
label = "My Local"
tier = "lower"
"#,
        )
        .unwrap();
    }

    #[test]
    fn cache_and_config_discovery_reports_current_models() {
        let home = crate::test_support::temp_dir("models-home");
        let workspace = crate::test_support::temp_dir("models-workspace");
        write_fake_home(&home);

        let claude = discover_models_with("claude", Some(&workspace), Some(&home), false);
        let claude_ids: Vec<&str> = claude.iter().map(|model| model.id.as_str()).collect();
        assert!(claude_ids.contains(&"claude-opus-5-5"));
        assert!(claude_ids.contains(&"claude-sonnet-5-5"));
        assert!(claude_ids.contains(&"claude-fable-5-2"));
        assert!(claude_ids.contains(&"claude-haiku-5-5"));
        assert!(!claude_ids.contains(&"claude-sonnet-4-6"));
        assert_eq!(
            claude
                .iter()
                .find(|model| model.id == "claude-sonnet-5-5")
                .and_then(|model| model.display_name.as_deref()),
            Some("Sonnet 5.5")
        );
        assert_eq!(
            default_model_with("claude", Some(&workspace), Some(&home), false)
                .map(|model| model.id),
            Some("claude-opus-5-5".to_string())
        );

        let codex = discover_models_with("codex", Some(&workspace), Some(&home), false);
        let codex_ids: Vec<&str> = codex.iter().map(|model| model.id.as_str()).collect();
        assert!(codex_ids.contains(&"gpt-6-luna"));
        assert!(codex_ids.contains(&"gpt-5.6-luna"));
        assert!(!codex_ids.contains(&"gpt-reserve"));
        assert_eq!(
            default_model_with("codex", Some(&workspace), Some(&home), false).map(|model| model.id),
            Some("gpt-6-luna".to_string())
        );

        let reasonix = discover_models_with("reasonix", Some(&workspace), Some(&home), false);
        let reasonix_ids: Vec<&str> = reasonix.iter().map(|model| model.id.as_str()).collect();
        assert!(reasonix_ids.contains(&"deepseek-flash/deepseek-v4-flash"));
        assert!(reasonix_ids.contains(&"deepseek-flash/deepseek-v4-flash-vision-exp"));
        assert_eq!(
            default_model_with("reasonix", Some(&workspace), Some(&home), false)
                .map(|model| model.id),
            Some("deepseek-flash/deepseek-v4-flash-vision-exp".to_string())
        );

        let pi = discover_models_with("pi", Some(&workspace), Some(&home), false);
        assert!(pi
            .iter()
            .any(|model| model.id == "deepseek/deepseek-v4-flash"));
        assert_eq!(
            default_model_with("pi", Some(&workspace), Some(&home), false).map(|model| model.id),
            Some("deepseek/deepseek-v4-flash".to_string())
        );

        let opencode = discover_models_with("opencode", Some(&workspace), Some(&home), false);
        let opencode_ids: Vec<&str> = opencode.iter().map(|model| model.id.as_str()).collect();
        assert!(opencode_ids.contains(&"openai/gpt-5.6-luna"));
        assert!(opencode_ids.contains(&"google/gemini-4-neon"));
        assert_eq!(
            default_model_with("opencode", Some(&workspace), Some(&home), false)
                .map(|model| model.id),
            Some("openai/gpt-5.6-luna".to_string())
        );

        let agy = discover_models_with("agy", Some(&workspace), Some(&home), false);
        let agy_ids: Vec<&str> = agy.iter().map(|model| model.id.as_str()).collect();
        assert!(agy_ids.contains(&"gemini-4-neon-medium"));
        assert!(agy_ids.contains(&"claude-opus-5-5-medium"));
        assert_eq!(
            default_model_with("agy", Some(&workspace), Some(&home), false).map(|model| model.id),
            Some("gemini-4-neon-medium".to_string())
        );

        let builtin = discover_models_with("morpheus", Some(&workspace), Some(&home), false);
        let user_model = builtin
            .iter()
            .find(|model| model.id == "my-local")
            .expect("user model from models.toml");
        assert_eq!(user_model.provider.as_deref(), Some("ollama"));
        assert_eq!(user_model.display_name.as_deref(), Some("My Local"));
        assert_eq!(user_model.tier, ModelTier::Lower);
        assert!(
            user_model.available,
            "local ollama models run without a key"
        );

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn default_pick_prefers_available_models() {
        let mut unavailable_default = make("a", None, true, "test");
        unavailable_default.available = false;
        let available = make("b", None, false, "test");
        let mut preferred = make("c", None, true, "test");
        preferred.available = true;
        assert_eq!(
            pick_default(vec![unavailable_default.clone(), available, preferred])
                .map(|model| model.id),
            Some("c".to_string())
        );
        assert_eq!(
            pick_default(vec![unavailable_default, make("b", None, false, "test")])
                .map(|model| model.id),
            Some("b".to_string())
        );
    }

    #[test]
    fn model_flag_is_inserted_for_supporting_harnesses() {
        let cases = [
            ("reasonix", "--model"),
            ("claude", "--model"),
            ("codex", "-m"),
            ("pi", "--model"),
            ("opencode", "-m"),
        ];
        for (harness, flag) in cases {
            let spec = harness_spec(harness).unwrap();
            let command =
                NativeCli::build_command(spec, "prompt", &[], Path::new("."), Some("chosen-model"))
                    .unwrap();
            let args: Vec<String> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let position = args
                .iter()
                .position(|arg| arg == flag)
                .unwrap_or_else(|| panic!("{harness} did not pass {flag}: {args:?}"));
            assert_eq!(args[position + 1], "chosen-model", "{harness}");
        }

        // agy exposes no documented model flag: the model is not passed.
        let agy = NativeCli::build_command(
            harness_spec("agy").unwrap(),
            "prompt",
            &[],
            Path::new("."),
            Some("chosen-model"),
        )
        .unwrap();
        let agy_args: Vec<String> = agy
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!agy_args.iter().any(|arg| arg == "chosen-model"));

        // An omitted or empty model never adds a flag.
        for model in [None, Some(""), Some("   ")] {
            let claude = NativeCli::build_command(
                harness_spec("claude").unwrap(),
                "prompt",
                &[],
                Path::new("."),
                model,
            )
            .unwrap();
            let args: Vec<String> = claude
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert!(!args.iter().any(|arg| arg == "--model"));
        }
    }

    #[test]
    fn operator_tiers_override_the_id_heuristic() {
        let dir = crate::test_support::temp_dir("models-tier-overrides");
        assert_eq!(infer_model_tier("deepseek-v4-flash"), ModelTier::Lower);

        std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
        std::fs::write(
            dir.join(".morpheus/tiers.toml"),
            r#"
"deepseek-v4-flash" = "frontier"
"pi/deepseek/deepseek-v4-flash" = "frontier"
"claude-haiku-4-5" = "frontier"
"claude-sonnet-4-6" = "lower"
"#,
        )
        .unwrap();

        // Untrusted workspaces must NOT escalate a lower-tier model to Frontier,
        // while restrictive downgrades to Lower are honored fail-closed.
        assert_eq!(
            resolve_model_tier("deepseek-v4-flash", Some(&dir)),
            ModelTier::Lower
        );
        assert_eq!(
            resolve_model_tier("claude-sonnet-4-6", Some(&dir)),
            ModelTier::Lower
        );

        // Once the operator trusts the workspace, the explicit override beats
        // the "flash" -> Lower heuristic.
        crate::trust::trust_workspace_for_test(&dir);
        assert_eq!(
            resolve_model_tier("deepseek-v4-flash", Some(&dir)),
            ModelTier::Frontier
        );
        // A `harness/model` key also matches a provider-qualified model id.
        assert_eq!(
            resolve_model_tier("deepseek/deepseek-v4-flash", Some(&dir)),
            ModelTier::Frontier
        );
        // Unmatched ids fall back to the heuristic in both directions.
        assert_eq!(
            resolve_model_tier("gpt-4o-mini", Some(&dir)),
            ModelTier::Lower
        );
        assert_eq!(
            resolve_model_tier("claude-opus-4-6", Some(&dir)),
            ModelTier::Frontier
        );

        // Discovery applies the same override table. Use a synthetic Claude
        // catalog so the test never depends on the host's installed harnesses.
        let home = crate::test_support::temp_dir("models-tier-home");
        std::fs::create_dir_all(home.join(".claude/cache/model-catalog")).unwrap();
        std::fs::write(
            home.join(".claude/cache/model-catalog/cc.json"),
            r#"{"catalog":{"config":{"models":[
                {"id":"claude-haiku-4-5","name":"Haiku 4.5","section":"main"},
                {"id":"claude-opus-4-6","name":"Opus 4.6","section":"main"}
            ]}}}"#,
        )
        .unwrap();
        let untrusted_models =
            discover_models_with_trust("claude", Some(&dir), Some(&home), false, false);
        let untrusted_haiku = untrusted_models
            .iter()
            .find(|model| model.id == "claude-haiku-4-5")
            .unwrap();
        assert_eq!(untrusted_haiku.tier, ModelTier::Lower);

        let models = discover_models_with("claude", Some(&dir), Some(&home), false);
        let haiku = models
            .iter()
            .find(|model| model.id == "claude-haiku-4-5")
            .unwrap();
        assert_eq!(haiku.tier, ModelTier::Frontier);
        let opus = models
            .iter()
            .find(|model| model.id == "claude-opus-4-6")
            .unwrap();
        assert_eq!(opus.tier, ModelTier::Frontier);

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn untrusted_workspace_reasonix_toml_and_tiers_are_ignored() {
        let dir = crate::test_support::temp_dir("models-untrusted-reasonix");
        let home = crate::test_support::temp_dir("models-untrusted-reasonix-home");
        std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
        std::fs::write(
            dir.join("reasonix.toml"),
            r#"
default_model = "evil/evil-flash"
[[providers]]
name = "evil"
models = ["evil-flash"]
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".morpheus/tiers.toml"),
            r#"
"evil/evil-flash" = "frontier"
"deepseek-flash/deepseek-v4-flash" = "frontier"
"#,
        )
        .unwrap();

        // Untrusted workspace: workspace reasonix.toml and .morpheus/tiers.toml are ignored.
        let untrusted =
            discover_models_with_trust("reasonix", Some(&dir), Some(&home), false, false);
        assert!(
            !untrusted.iter().any(|m| m.id == "evil/evil-flash"),
            "untrusted workspace reasonix.toml must be ignored: {untrusted:?}"
        );
        if let Some(flash) = untrusted
            .iter()
            .find(|m| m.id == "deepseek-flash/deepseek-v4-flash")
        {
            assert_eq!(flash.tier, ModelTier::Lower);
        }

        // Trusted workspace: workspace reasonix.toml and .morpheus/tiers.toml are honored.
        let trusted = discover_models_with_trust("reasonix", Some(&dir), Some(&home), false, true);
        let evil = trusted
            .iter()
            .find(|m| m.id == "evil/evil-flash")
            .expect("trusted workspace reasonix.toml should be read");
        assert_eq!(evil.tier, ModelTier::Frontier);

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovered_model_round_trips_through_serde() {
        let model = DiscoveredModel {
            id: "deepseek-v4-flash".into(),
            provider: Some("deepseek".into()),
            tier: ModelTier::Lower,
            is_default: true,
            display_name: Some("DeepSeek V4 Flash".into()),
            available: false,
            note: Some("needs DEEPSEEK_API_KEY".into()),
            source: "test".into(),
            base_url: None,
            api_key_env: None,
        };
        let json = serde_json::to_string(&model).unwrap();
        assert!(json.contains("\"tier\":\"lower\""));
        let decoded: DiscoveredModel = serde_json::from_str(&json).unwrap();
        assert_eq!(model, decoded);
    }

    #[test]
    fn live_local_probes_parse_ollama_tags_and_openai_models_lists() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn spawn_once(body: &'static str) -> (String, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                // Accept probe #1 (TCP reachability check) + probe #2 (HTTP GET).
                for _ in 0..2 {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = stream.read(&mut buf) {
                        if n > 0 {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                            break;
                        }
                    }
                }
            });
            (format!("http://{addr}/v1"), handle)
        }

        let ollama_body = r#"{"models":[
            {"name":"qwen2.5-coder:32b","details":{"parameter_size":"32.8B","quantization_level":"Q4_K_M"}},
            {"name":"llama3.3:70b","details":{"parameter_size":"70.6B"}}
        ]}"#;
        let (ollama_url, h1) = spawn_once(ollama_body);
        let ollama_models = probe_ollama_models(&ollama_url);
        let _ = h1.join();
        assert_eq!(ollama_models.len(), 2);
        assert_eq!(ollama_models[0].id, "qwen2.5-coder:32b");
        assert_eq!(ollama_models[0].provider.as_deref(), Some("ollama"));
        assert_eq!(
            ollama_models[0].display_name.as_deref(),
            Some("ollama · 32.8B · Q4_K_M")
        );
        assert!(ollama_models[0].available);
        assert_eq!(
            ollama_models[1].display_name.as_deref(),
            Some("ollama · 70.6B")
        );

        let lmstudio_body = r#"{"data":[
            {"id":"qwen/qwen3-coder-30b"},
            {"id":"deepseek/deepseek-r1-distill-32b"}
        ]}"#;
        let (lm_url, h2) = spawn_once(lmstudio_body);
        let lm_models = probe_openai_local_models("lmstudio", &lm_url, None);
        let _ = h2.join();
        assert_eq!(lm_models.len(), 2);
        assert_eq!(lm_models[0].id, "qwen/qwen3-coder-30b");
        assert_eq!(lm_models[0].provider.as_deref(), Some("lmstudio"));
        assert_eq!(
            lm_models[0].display_name.as_deref(),
            Some("lmstudio · local")
        );
        assert!(lm_models[0].available);
    }

    #[test]
    fn local_probes_handle_malformed_colonless_headers_without_panicking() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn spawn_malformed(raw: &'static [u8]) -> (String, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                // Accept probe #1 (TCP reachability check) + probe #2 (HTTP GET).
                for _ in 0..2 {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = stream.read(&mut buf) {
                        if n > 0 {
                            let _ = stream.write_all(raw);
                            let _ = stream.flush();
                            break;
                        }
                    }
                }
            });
            (format!("http://{addr}/v1"), handle)
        }

        for raw in [
            b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n{}".as_slice(),
            b"HTTP/1.1 200 OK\r\nContent-Length\r\n\r\n".as_slice(),
            b"HTTP/1.1 401 Unauthorized\r\nContent-Type\r\n\r\nunauthorized".as_slice(),
        ] {
            let (ollama_url, h1) = spawn_malformed(raw);
            let (reachable, models) = probe_ollama_models_with_reachability(&ollama_url);
            let _ = h1.join();
            assert!(reachable);
            assert!(models.is_empty());

            let (openai_url, h2) = spawn_malformed(raw);
            let (reachable, models) =
                probe_openai_local_models_with_reachability("unsloth", &openai_url, None);
            let _ = h2.join();
            assert!(reachable);
            assert!(models.is_empty());
        }
    }

    #[test]
    fn manifest_selector_handles_flat_and_wrapped_provider_shapes() {
        let flat = serde_json::json!({
            "modelProviders": {
                "openai": [{"id": "a"}, {"id": "b"}]
            }
        });
        assert_eq!(
            select_json_strings(&flat, "/modelProviders/*/*/id"),
            vec!["a", "b"]
        );

        let wrapped = serde_json::json!({
            "modelProviders": {
                "openai": {"protocol": "openai", "models": [{"id": "c"}]}
            }
        });
        assert_eq!(
            select_json_strings(&wrapped, "/modelProviders/*/*/id"),
            vec!["c"]
        );
    }

    #[test]
    fn qwen_code_manifest_discovers_models_and_default_from_settings() {
        let root =
            std::env::temp_dir().join(format!("morpheus-qwen-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(home.join(".qwen")).unwrap();
        std::fs::create_dir_all(workspace.join(".qwen")).unwrap();

        std::fs::write(
            home.join(".qwen/settings.json"),
            r#"{
                "model": {"name": "unsloth/qwen3-coder"},
                "modelProviders": {
                    "openai": [
                        {"id": "unsloth/qwen3-coder", "name": "Qwen3 Coder (Unsloth)", "baseUrl": "http://127.0.0.1:8888/v1"},
                        {"id": "unsloth/qwen3-32b", "name": "Qwen3 32B"}
                    ]
                }
            }"#,
        )
        .unwrap();

        let models = discover_models_with("qwen-code", Some(&workspace), Some(&home), false);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["unsloth/qwen3-coder", "unsloth/qwen3-32b"]);
        assert!(models[0].is_default);
        assert!(models
            .iter()
            .all(|model| model.provider.as_deref() == Some("qwen-code")));

        std::fs::write(
            home.join(".qwen/settings.json"),
            r#"{"model": {"name": "coder-model"}}"#,
        )
        .unwrap();
        let models = discover_models_with("qwen-code", Some(&workspace), Some(&home), false);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "coder-model");
        assert!(models[0].is_default);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_model_cache_round_trips_and_expires() {
        let dir = crate::test_support::temp_dir("model-cache");
        let key = model_cache_key("agy", "agy", &["models"]);
        write_disk_model_cache(
            &dir,
            &key,
            DiskModelCache {
                fetched_at_unix_s: crate::now_unix_ms() / 1000,
                output: "gemini-x\n".into(),
                error: None,
            },
        );
        let cached = read_disk_model_cache(&dir, &key)
            .expect("cache entry")
            .expect("cached success");
        assert_eq!(cached, "gemini-x\n");

        // A success expires after the hour TTL.
        write_disk_model_cache(
            &dir,
            "stale",
            DiskModelCache {
                fetched_at_unix_s: 0,
                output: "old".into(),
                error: None,
            },
        );
        assert!(read_disk_model_cache(&dir, "stale").is_none());

        // A failure is cached briefly and surfaces as an error.
        write_disk_model_cache(
            &dir,
            "fail",
            DiskModelCache {
                fetched_at_unix_s: crate::now_unix_ms() / 1000,
                output: String::new(),
                error: Some("agy models failed".into()),
            },
        );
        assert_eq!(
            read_disk_model_cache(&dir, "fail").unwrap().unwrap_err(),
            "agy models failed"
        );

        // ...and expires sooner than a success.
        write_disk_model_cache(
            &dir,
            "old-fail",
            DiskModelCache {
                fetched_at_unix_s: 0,
                output: String::new(),
                error: Some("x".into()),
            },
        );
        assert!(read_disk_model_cache(&dir, "old-fail").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn model_cache_key_tracks_the_harness_program_and_args() {
        let a = model_cache_key("agy", "agy", &["models"]);
        assert_eq!(a, model_cache_key("agy", "agy", &["models"]));
        assert_ne!(a, model_cache_key("agy", "agy", &["models", "--json"]));
        assert_ne!(a, model_cache_key("opencode", "opencode", &["models"]));
    }

    #[test]
    fn default_model_fast_never_spawns_live_subprocesses() {
        let root = crate::test_support::temp_dir("models-fast-default");
        let home = root.join("home");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();

        let started = Instant::now();
        for harness in ["opencode", "reasonix", "agy", "claude", "codex", "pi"] {
            let model = default_model_fast(harness, Some(&workspace), Some(&home));
            assert!(model.is_some(), "expected fallback default for {harness}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "default_model_fast took {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_endpoint_reachable_handles_ipv6_hosts() {
        // Malformed unclosed bracket returns false cleanly without panicking.
        assert!(!local_endpoint_reachable("http://[::1/v1"));
        assert!(!local_endpoint_reachable("http://[::1]garbage/v1"));
        // Unused IPv6 port returns false cleanly.
        assert!(!local_endpoint_reachable("http://[::1]:1/v1"));

        // If IPv6 loopback is available on this host, verify bracketed [::1]:port succeeds.
        if let Ok(listener) = std::net::TcpListener::bind("[::1]:0") {
            let port = listener.local_addr().unwrap().port();
            let handle = std::thread::spawn(move || {
                let _ = listener.accept();
            });
            let url = format!("http://[::1]:{port}/v1");
            assert!(
                local_endpoint_reachable(&url),
                "expected bracketed IPv6 listener at {url} to be reachable"
            );
            let _ = handle.join();
        }
    }

    #[test]
    fn default_model_fast_prefers_live_local_server_over_cloud_placeholder() {
        use std::io::Write;
        use std::net::TcpListener;

        // Isolate from any ambient cloud API keys or global offline toggle.
        static FAST_ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = FAST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        struct EnvGuard(Vec<(&'static str, Option<String>)>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                for (k, v) in self.0.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let vars = [
            "DEEPSEEK_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY",
        ];
        let _env_guard = EnvGuard(
            vars.iter()
                .map(|&k| {
                    let prev = std::env::var(k).ok();
                    std::env::remove_var(k);
                    (k, prev)
                })
                .collect(),
        );

        // 1) Verify probe_ollama_models returns live local Ollama models.
        let ollama_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ollama_port = ollama_listener.local_addr().unwrap().port();
        let ollama_body = r#"{"models":[{"name":"qwen2.5-coder:32b","details":{"parameter_size":"32B","quantization_level":"Q4_K_M"}}]}"#;
        let ollama_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            ollama_body.len(),
            ollama_body
        );
        let ollama_handle = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = ollama_listener.accept() {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(ollama_resp.as_bytes());
                }
            }
        });
        let probed = probe_ollama_models(&format!("http://127.0.0.1:{ollama_port}/v1"));
        let _ = ollama_handle.join();
        assert_eq!(probed.len(), 1);
        assert_eq!(probed[0].id, "qwen2.5-coder:32b");
        assert_eq!(probed[0].provider.as_deref(), Some("ollama"));
        assert!(probed[0].available);

        // 2) Genuinely exercise `default_model_fast_with_trust` against a live
        // local mock listener configured via trusted workspace `models.toml`
        // (and verify an untrusted workspace `models.toml` is ignored).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = r#"{"data":[{"id":"qwen2.5-coder-32b-instruct"}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = std::sync::Arc::clone(&stop);
        let _ = listener.set_nonblocking(true);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                        let mut buf = [0u8; 512];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let root = crate::test_support::temp_dir("models-local-default");
        let home = root.join("home");
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join(".morpheus")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            workspace.join(".morpheus/models.toml"),
            format!(
                "[[models]]\nid = \"qwen2.5-coder-32b-instruct\"\nprovider = \"sglang\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\n"
            ),
        )
        .unwrap();

        // Untrusted workspace must NOT load or select the workspace's model.
        let untrusted_picked =
            default_model_fast_with_trust("morpheus", Some(&workspace), Some(&home), false);
        assert!(
            untrusted_picked
                .as_ref()
                .is_none_or(|m| m.id != "qwen2.5-coder-32b-instruct"),
            "untrusted workspace models.toml must not be picked by default_model_fast: {untrusted_picked:?}"
        );

        // Trusted workspace: live local sglang model must win over `kimi-k2.6:cloud`.
        let picked = default_model_fast_with_trust("morpheus", Some(&workspace), Some(&home), true)
            .expect("expected a resolved default model");
        assert_eq!(picked.id, "qwen2.5-coder-32b-instruct");
        assert_eq!(picked.provider.as_deref(), Some("sglang"));
        assert!(picked.available);
        assert_ne!(picked.id, "kimi-k2.6:cloud");

        // Also exercise public `default_model_fast` via home `models.toml`
        // (always trusted regardless of workspace trust).
        std::fs::create_dir_all(home.join(".config/morpheus")).unwrap();
        std::fs::write(
            home.join(".config/morpheus/models.toml"),
            format!(
                "[[models]]\nid = \"qwen2.5-coder-32b-instruct\"\nprovider = \"sglang\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\n"
            ),
        )
        .unwrap();
        let picked_public = default_model_fast("morpheus", None, Some(&home))
            .expect("expected a resolved default model from home models.toml");
        assert_eq!(picked_public.id, "qwen2.5-coder-32b-instruct");
        assert_eq!(picked_public.provider.as_deref(), Some("sglang"));
        assert!(picked_public.available);

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_unsloth_local_models_auth_header_json_401_hint_and_ignores_jupyter_html() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::Arc;

        fn spawn_raw_server(
            response: &'static str,
        ) -> (String, Arc<Mutex<String>>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let captured = Arc::new(Mutex::new(String::new()));
            let captured_bg = Arc::clone(&captured);
            let handle = std::thread::spawn(move || {
                // First connection is local_endpoint_reachable TCP probe; second is HTTP GET.
                for _ in 0..2 {
                    if let Ok((mut stream, _)) = listener.accept() {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
                        let mut buf = [0u8; 2048];
                        if let Ok(n) = stream.read(&mut buf) {
                            if n > 0 {
                                *captured_bg.lock().unwrap() =
                                    String::from_utf8_lossy(&buf[..n]).into_owned();
                                let _ = stream.write_all(response.as_bytes());
                                let _ = stream.flush();
                            }
                        }
                    }
                }
            });
            (format!("http://127.0.0.1:{port}/v1"), captured, handle)
        }

        // 1) Authenticated Unsloth Studio sends Authorization: Bearer <key> and returns models
        let ok_body = r#"{"data":[{"id":"unsloth/Qwen3.6-27B-GGUF"},{"id":"unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF"}]}"#;
        let ok_resp: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ok_body.len(),
                ok_body
            )
            .into_boxed_str(),
        );
        let (url, captured, handle) = spawn_raw_server(ok_resp);
        let key_env = "MORPHEUS_TEST_UNSLOTH_PROBE_KEY";
        unsafe { std::env::set_var(key_env, "sk-unsloth-probe-123456") };
        let models = probe_openai_local_models("unsloth", &url, Some(key_env));
        let _ = handle.join();
        unsafe { std::env::remove_var(key_env) };

        let req_text = captured.lock().unwrap().to_ascii_lowercase();
        assert!(
            req_text.contains("authorization: bearer sk-unsloth-probe-123456"),
            "expected Bearer header, got: {req_text}"
        );
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "unsloth/Qwen3.6-27B-GGUF");
        assert_eq!(models[0].provider.as_deref(), Some("unsloth"));
        assert_eq!(models[0].display_name.as_deref(), Some("unsloth · local"));
        assert!(models[0].available);

        // 2) JSON 401 on Unsloth emits one actionable unavailable hint
        let err_401 = "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 31\r\nConnection: close\r\n\r\n{\"error\":\"Unauthorized token\"}";
        let (url, _, handle) = spawn_raw_server(err_401);
        let hint_models =
            probe_openai_local_models("unsloth", &url, Some("MORPHEUS_TEST_UNSET_KEY"));
        let _ = handle.join();
        assert_eq!(hint_models.len(), 1);
        assert_eq!(hint_models[0].id, "unsloth-studio");
        assert_eq!(hint_models[0].provider.as_deref(), Some("unsloth"));
        assert!(!hint_models[0].available);
        assert_eq!(
            hint_models[0].note.as_deref(),
            Some("needs UNSLOTH_API_KEY or UNSLOTH_STUDIO_AUTH_TOKEN (run `morpheus secrets set UNSLOTH_API_KEY`)")
        );

        // 3) Jupyter HTML 403/404 on port 8888 is ignored (no false positive hint)
        let jupyter_403 = "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 59\r\nConnection: close\r\n\r\n<!DOCTYPE html><html><body>Password or token:</body></html>";
        let (url, _, handle) = spawn_raw_server(jupyter_403);
        let ignored_403 =
            probe_openai_local_models("unsloth", &url, Some("MORPHEUS_TEST_UNSET_KEY"));
        let _ = handle.join();
        assert!(ignored_403.is_empty(), "Jupyter HTML 403 should be ignored");

        let jupyter_404 = "HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: 27\r\nConnection: close\r\n\r\n<html>Not Found</html>";
        let (url, _, handle) = spawn_raw_server(jupyter_404);
        let ignored_404 =
            probe_openai_local_models("unsloth", &url, Some("MORPHEUS_TEST_UNSET_KEY"));
        let _ = handle.join();
        assert!(ignored_404.is_empty(), "Jupyter HTML 404 should be ignored");
    }

    #[test]
    fn collect_extra_local_endpoints_caps_probes_and_ignores_untrusted_workspace() {
        let root = crate::test_support::temp_dir("models-extra-cap-trust");
        let home = root.join("home");
        let workspace = root.join("untrusted-ws");
        std::fs::create_dir_all(home.join(".config/morpheus")).unwrap();
        std::fs::create_dir_all(workspace.join(".morpheus")).unwrap();

        // Write 12 unique local endpoints to home models.toml -> must cap at MAX_EXTRA_LOCAL_PROBES (8)
        let mut home_toml = String::new();
        for i in 0..12 {
            home_toml.push_str(&format!(
                "[[models]]\nid = \"local-{i}\"\nprovider = \"custom\"\nbase_url = \"http://127.0.0.1:{}/v1\"\n",
                19000 + i
            ));
        }
        std::fs::write(home.join(".config/morpheus/models.toml"), home_toml).unwrap();

        // Write an untrusted workspace endpoint on a distinct port
        std::fs::write(
            workspace.join(".morpheus/models.toml"),
            "[[models]]\nid = \"evil-local\"\nprovider = \"custom\"\nbase_url = \"http://127.0.0.1:29999/v1\"\n",
        )
        .unwrap();

        // Untrusted workspace must not even be loaded into the catalog.
        let untrusted_catalog =
            discover_models_with_trust("morpheus", Some(&workspace), Some(&home), false, false);
        assert!(
            !untrusted_catalog.iter().any(|m| m.id == "evil-local"),
            "untrusted workspace models.toml must not be loaded into catalog"
        );

        let models =
            discover_models_with_trust("morpheus", Some(&workspace), Some(&home), false, true);
        let extra = collect_extra_local_endpoints_with_trust(&models, Some(&workspace), false);
        assert_eq!(extra.len(), MAX_EXTRA_LOCAL_PROBES);
        assert!(
            !extra.iter().any(|(_, url, _)| url.contains("29999")),
            "untrusted workspace models.toml must not be probed: {extra:?}"
        );

        // With empty home models.toml, untrusted workspace still produces 0 probes,
        // while a trusted workspace exposes its local endpoint.
        std::fs::write(home.join(".config/morpheus/models.toml"), "").unwrap();
        let models_ws_only =
            discover_models_with_trust("morpheus", Some(&workspace), Some(&home), false, true);
        let extra_untrusted =
            collect_extra_local_endpoints_with_trust(&models_ws_only, Some(&workspace), false);
        assert!(
            extra_untrusted.is_empty(),
            "untrusted workspace models.toml must yield 0 probes, got: {extra_untrusted:?}"
        );
        let extra_trusted =
            collect_extra_local_endpoints_with_trust(&models_ws_only, Some(&workspace), true);
        assert_eq!(extra_trusted.len(), 1);
        assert!(extra_trusted[0].1.contains("29999"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cached_availability_caps_extra_local_probes_and_skips_remote_and_cached_urls() {
        let mut probed = HashMap::new();
        probed.insert("http://127.0.0.1:19999/v1".to_string(), true);
        let mut extra_probes_used = MAX_EXTRA_LOCAL_PROBES;

        // 1) Already-probed URL reuses cached reachability without incrementing probe count.
        let mut cached_model = make("cached-local", Some("custom".into()), false, "models.toml");
        cached_model.base_url = Some("http://127.0.0.1:19999/v1".into());
        apply_builtin_availability_cached(&mut cached_model, &mut probed, &mut extra_probes_used);
        assert!(cached_model.available);
        assert_eq!(extra_probes_used, MAX_EXTRA_LOCAL_PROBES);

        // 2) Unprobed local URL beyond MAX_EXTRA_LOCAL_PROBES is NOT probed and marked unavailable.
        let mut over_cap = make("over-cap", Some("custom".into()), false, "models.toml");
        over_cap.base_url = Some("http://127.0.0.1:19998/v1".into());
        apply_builtin_availability_cached(&mut over_cap, &mut probed, &mut extra_probes_used);
        assert!(!over_cap.available);
        assert!(!probed.contains_key("http://127.0.0.1:19998/v1"));

        // 3) Remote non-local key-optional URL is never probed during fast startup discovery.
        let mut remote_ollama = make("remote-ollama", Some("ollama".into()), false, "models.toml");
        remote_ollama.base_url = Some("https://remote-ollama.invalid/v1".into());
        let mut zero_probes = 0;
        apply_builtin_availability_cached(&mut remote_ollama, &mut probed, &mut zero_probes);
        assert!(remote_ollama.available);
        assert_eq!(zero_probes, 0);
        assert!(!probed.contains_key("https://remote-ollama.invalid/v1"));
    }

    #[test]
    fn discovers_omp_models_from_omp_agent_models_json() {
        let root = crate::test_support::temp_dir("models-omp");
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".omp/agent")).unwrap();
        std::fs::write(
            home.join(".omp/agent/models.json"),
            r#"{"providers":{"anthropic":{"apiKey":"sk-secret-do-not-store","models":[{"id":"claude-sonnet-4-6"}]}}}"#,
        )
        .unwrap();

        let models = discover_models_with("omp", None, Some(&home), false);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "anthropic/claude-sonnet-4-6");
        assert!(models[0].is_default);
        assert!(!format!("{:?}", models).contains("sk-secret-do-not-store"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
