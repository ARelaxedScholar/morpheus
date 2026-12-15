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

fn load_tier_tables(workspace_dir: Option<&Path>) -> (Option<toml::Table>, Option<toml::Table>) {
    let workspace_table = workspace_dir
        .map(|workspace| workspace.join(".morpheus").join("tiers.toml"))
        .and_then(|path| load_tier_table(&path));
    let home_table = home_dir()
        .map(|home| home.join(".config").join("morpheus").join("tiers.toml"))
        .and_then(|path| load_tier_table(&path));
    (workspace_table, home_table)
}

pub fn resolve_model_tier(model_id: &str, workspace_dir: Option<&Path>) -> ModelTier {
    let (workspace_table, home_table) = load_tier_tables(workspace_dir);
    resolve_model_tier_with_tables(
        model_id,
        None,
        workspace_table.as_ref(),
        home_table.as_ref(),
    )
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
    // Respect the global offline switch for every caller, including the TUI's
    // background catalog and `default_model_with`.
    let live = live && live_discovery_enabled();
    let canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let mut models = match canonical {
        "reasonix" => discover_reasonix(workspace_dir, home, live),
        "pi" => discover_pi(home),
        "opencode" => discover_opencode(home, live),
        "claude" => discover_claude(home),
        "codex" => discover_codex(home),
        "agy" => discover_agy(home, live),
        "morpheus" => morpheus_models(workspace_dir, home, live),
        other => {
            if let Some(manifest) = custom_harness_manifest(other) {
                let discovered = discover_manifest_models(&manifest, workspace_dir, home);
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
        let (workspace_table, home_table) = load_tier_tables(workspace_dir);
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
    let canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let offline = discover_models_with(canonical, workspace_dir, home, false);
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
        for model in &mut checked {
            if is_local_model(model) {
                apply_builtin_availability(model, true);
            }
        }
    }
    pick_default(checked)
}

/// Public helper exposing deterministic default selection over a discovered slice.
pub fn pick_default_model(models: &[DiscoveredModel]) -> Option<DiscoveredModel> {
    pick_default(models.to_vec())
}

/// Deterministic default resolution for a supplied catalog. Prefer an
/// explicitly flagged model that is usable, then any usable model, then the
/// flagged entry, then the first entry.
fn pick_default(models: Vec<DiscoveredModel>) -> Option<DiscoveredModel> {
    if let Some(model) = models
        .iter()
        .find(|model| model.is_default && model.available)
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
    let mut models = discover_reasonix_with_timeout(workspace_dir, home, live, timeout);
    if !models.is_empty() {
        let (workspace_table, home_table) = load_tier_tables(workspace_dir);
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
    workspace_dir: Option<&Path>,
    home: Option<&Path>,
    live: bool,
) -> Vec<DiscoveredModel> {
    discover_reasonix_with_timeout(workspace_dir, home, live, Duration::from_secs(5))
}

fn discover_reasonix_with_timeout(
    workspace_dir: Option<&Path>,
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
    if let Some(ws) = workspace_dir {
        let path = ws.join("reasonix.toml");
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
            "ollama/qwen3.5:cloud",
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
                mark_default(&mut models, default.as_deref());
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
    workspace_dir: Option<&Path>,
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
        let Some(path) = resolve_manifest_config_path(raw_path, workspace_dir, home) else {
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
    ("qwen3.5:cloud", "ollama", "Qwen 3.5 Cloud"),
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

fn morpheus_models(
    workspace_dir: Option<&Path>,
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

    // Home config first, workspace config second, so a project can override a
    // user-wide model entry.
    let mut paths = Vec::new();
    if let Some(home) = home {
        paths.push(home.join(".config/morpheus/models.toml"));
    }
    if let Some(workspace) = workspace_dir {
        paths.push(workspace.join(".morpheus/models.toml"));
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

    for model in &mut models {
        apply_builtin_availability(model, live);
    }

    if live {
        let local_models = discover_live_local_models();
        let has_live_ollama = local_models
            .iter()
            .any(|m| m.provider.as_deref() == Some("ollama"));
        if has_live_ollama {
            // Replace the synthetic `qwen3.5:cloud` placeholder with the
            // user's actual locally pulled Ollama models (unless they
            // explicitly pinned it in `models.toml`).
            models.retain(|m| {
                !(m.source == "builtin"
                    && m.provider.as_deref() == Some("ollama")
                    && m.id == "qwen3.5:cloud")
            });
        }
        let mut fresh_local = Vec::new();
        for local in local_models {
            if let Some(existing) = models
                .iter_mut()
                .find(|m| m.id == local.id && m.provider == local.provider)
            {
                existing.available = true;
                existing.note = None;
                if existing.display_name.is_none() {
                    existing.display_name = local.display_name;
                }
            } else {
                fresh_local.push(local);
            }
        }
        if !fresh_local.is_empty() {
            // Show live discovered local models first so users running Ollama,
            // LM Studio, vLLM, or llama.cpp see their installed models right at
            // the top of Ctrl+P.
            fresh_local.extend(models);
            models = fresh_local;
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
    ureq::AgentBuilder::new()
        .timeout_connect(LOCAL_TCP_PROBE_TIMEOUT)
        .timeout(Duration::from_millis(300))
        .build()
}

/// Probe a running Ollama server's `/api/tags` endpoint for installed local models.
fn probe_ollama_models(base_url: &str) -> Vec<DiscoveredModel> {
    if !local_endpoint_reachable(base_url) {
        return Vec::new();
    }
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let url = format!("{root}/api/tags");
    let Ok(resp) = local_probe_agent().get(&url).call() else {
        return Vec::new();
    };
    let Ok(body) = resp.into_string() else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<Value>(&body) else {
        return Vec::new();
    };
    let Some(entries) = json.get("models").and_then(Value::as_array) else {
        return Vec::new();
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
    out
}

/// Probe a running local OpenAI-compatible server (`lmstudio`, `vllm`, `llamacpp`)
/// via `GET <base_url>/models`.
fn probe_openai_local_models(provider: &str, base_url: &str) -> Vec<DiscoveredModel> {
    if !local_endpoint_reachable(base_url) {
        return Vec::new();
    }
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let Ok(resp) = local_probe_agent().get(&url).call() else {
        return Vec::new();
    };
    let Ok(body) = resp.into_string() else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<Value>(&body) else {
        return Vec::new();
    };
    let Some(entries) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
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
    out
}

/// Probe Ollama, LM Studio, vLLM, and llama.cpp in parallel for running local
/// models. Unreachable ports fail in <1ms on localhost (`ECONNREFUSED`).
fn discover_live_local_models() -> Vec<DiscoveredModel> {
    let ollama_url = ProviderConfig::resolve("ollama", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:11434/v1".into());
    let lmstudio_url = ProviderConfig::resolve("lmstudio", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:1234/v1".into());
    let vllm_url = ProviderConfig::resolve("vllm", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:8000/v1".into());
    let llamacpp_url = ProviderConfig::resolve("llamacpp", None)
        .map(|c| c.base_url)
        .unwrap_or_else(|_| "http://localhost:8080/v1".into());

    std::thread::scope(|s| {
        let t_ollama = s.spawn(|| probe_ollama_models(&ollama_url));
        let t_lmstudio = s.spawn(|| probe_openai_local_models("lmstudio", &lmstudio_url));
        let t_vllm = s.spawn(|| probe_openai_local_models("vllm", &vllm_url));
        let t_llamacpp = s.spawn(|| probe_openai_local_models("llamacpp", &llamacpp_url));

        let mut out = Vec::new();
        for handle in [t_ollama, t_lmstudio, t_vllm, t_llamacpp] {
            if let Ok(found) = handle.join() {
                out.extend(found);
            }
        }
        out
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
            let key_set = config.api_key_env.trim().is_empty()
                || crate::secrets::has_key(&config.api_key_env);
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
    let address = if host_port.contains(':') {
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

        let models = discover_models_with("morpheus", Some(&workspace), Some(&home), false);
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
"#,
        )
        .unwrap();

        // The explicit override beats the "flash" -> Lower heuristic.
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
        let lm_models = probe_openai_local_models("lmstudio", &lm_url);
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
}
