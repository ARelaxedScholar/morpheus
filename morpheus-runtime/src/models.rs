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

use crate::adapters::adapter_for;
use morpheus_core::ModelTier;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// One model a harness can route to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub provider: Option<String>,
    #[serde(with = "model_tier_serde")]
    pub tier: ModelTier,
    pub is_default: bool,
    /// Where the entry came from: a config path, `curated`, `fallback`, or an
    /// environment-key presence note for the built-in BYOK catalog.
    pub source: String,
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
    let canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let mut models = match canonical {
        "reasonix" => discover_reasonix(workspace_dir),
        "pi" => discover_pi(),
        "opencode" => discover_opencode(),
        "claude" => curated(
            "curated",
            &[
                ("claude-opus-4-6", false),
                ("claude-sonnet-4-6", true),
                ("claude-haiku-4-5", false),
            ],
        ),
        "codex" => curated(
            "curated",
            &[("gpt-5.4", true), ("o3", false), ("o4-mini", false)],
        ),
        "agy" => curated(
            "curated",
            &[
                ("gemini-4-neon", true),
                ("gemini-4-pro", false),
                ("gemini-4-flash", false),
            ],
        ),
        "morpheus" => morpheus_models(),
        _ => Vec::new(),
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

/// The harness default model: the entry flagged `is_default`, else the first
/// discovered entry.
pub fn default_model_for_harness(harness: &str) -> Option<DiscoveredModel> {
    let models = discover_models_for_harness(harness);
    let flagged = models.iter().find(|model| model.is_default).cloned();
    flagged.or_else(|| models.into_iter().next())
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
        source: source.into(),
    }
}

fn curated(source: &str, entries: &[(&str, bool)]) -> Vec<DiscoveredModel> {
    entries
        .iter()
        .map(|(id, is_default)| make(*id, None, *is_default, source))
        .collect()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Read a config file if it exists. The returned text is parsed immediately and
/// only model/provider identifiers survive; key material is discarded.
fn read_config(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

// ---------------------------------------------------------------------------
// reasonix
// ---------------------------------------------------------------------------

fn discover_reasonix(workspace_dir: Option<&Path>) -> Vec<DiscoveredModel> {
    let mut candidates = Vec::new();
    if let Some(ws) = workspace_dir {
        let path = ws.join("reasonix.toml");
        candidates.push((path.clone(), path.display().to_string()));
    } else {
        candidates.push((PathBuf::from("reasonix.toml"), "reasonix.toml".to_string()));
    }
    if let Some(home) = home_dir() {
        let path = home.join(".config/reasonix/config.toml");
        candidates.push((path.clone(), path.display().to_string()));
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

/// `default_model` plus one entry per `[[providers]]` table's `name`.
fn parse_reasonix_config(text: &str, source: &str) -> Vec<DiscoveredModel> {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return Vec::new();
    };
    let default_model = value.get("default_model").and_then(toml::Value::as_str);
    let Some(providers) = value.get("providers").and_then(toml::Value::as_array) else {
        return Vec::new();
    };
    providers
        .iter()
        .filter_map(|provider| {
            let name = provider.get("name").and_then(toml::Value::as_str)?;
            Some(make(
                name,
                Some(name.to_string()),
                default_model == Some(name),
                source,
            ))
        })
        .collect()
}

fn reasonix_fallback() -> Vec<DiscoveredModel> {
    vec![
        make(
            "deepseek-flash",
            Some("deepseek-flash".into()),
            true,
            "fallback",
        ),
        make(
            "deepseek-pro",
            Some("deepseek-pro".into()),
            false,
            "fallback",
        ),
    ]
}

// ---------------------------------------------------------------------------
// pi
// ---------------------------------------------------------------------------

fn discover_pi() -> Vec<DiscoveredModel> {
    if let Some(home) = home_dir() {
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

/// `providers.<name>.models[].id` becomes `name/id`.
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
                false,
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

fn discover_opencode() -> Vec<DiscoveredModel> {
    if let Some(home) = home_dir() {
        let path = home.join(".config/opencode/opencode.json");
        if let Some(text) = read_config(&path) {
            let models = parse_opencode_config(&text, &path.display().to_string());
            if !models.is_empty() {
                return models;
            }
        }
    }
    opencode_fallback()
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
            "anthropic/claude-sonnet-4-6",
            Some("anthropic".into()),
            true,
            "fallback",
        ),
        make("openai/gpt-5.4", Some("openai".into()), false, "fallback"),
        make(
            "google/gemini-2.5-pro",
            Some("google".into()),
            false,
            "fallback",
        ),
    ]
}

// ---------------------------------------------------------------------------
// built-in morpheus loop (BYOK presets)
// ---------------------------------------------------------------------------

/// `(model id, provider name, API key env var)` across the BYOK presets. An
/// empty env var marks a local endpoint that runs without a key.
const MORPHEUS_CATALOG: &[(&str, &str, &str)] = &[
    ("deepseek-chat", "deepseek", "DEEPSEEK_API_KEY"),
    ("deepseek-reasoner", "deepseek", "DEEPSEEK_API_KEY"),
    ("claude-sonnet-4-6", "anthropic", "ANTHROPIC_API_KEY"),
    ("gpt-5.4", "openai", "OPENAI_API_KEY"),
    ("gemini-2.5-pro", "gemini", "GEMINI_API_KEY"),
    ("ollama/qwen3.5:cloud", "ollama", ""),
];

fn morpheus_models() -> Vec<DiscoveredModel> {
    MORPHEUS_CATALOG
        .iter()
        .enumerate()
        .map(|(index, (id, provider, env))| {
            // Only presence is checked; key values are never read or stored.
            let source = if env.is_empty() {
                "local".to_string()
            } else if std::env::var_os(env).is_some() {
                format!("env:{env} set")
            } else {
                format!("env:{env} unset")
            };
            make(*id, Some((*provider).to_string()), index == 0, source)
        })
        .collect()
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
    fn curated_harnesses_report_their_documented_defaults() {
        assert_eq!(
            default_model_for_harness("claude").map(|model| model.id),
            Some("claude-sonnet-4-6".to_string())
        );
        assert_eq!(
            default_model_for_harness("codex").map(|model| model.id),
            Some("gpt-5.4".to_string())
        );
        assert_eq!(
            default_model_for_harness("agy").map(|model| model.id),
            Some("gemini-4-neon".to_string())
        );
        assert_eq!(
            default_model_for_harness("builtin").map(|model| model.id),
            Some("deepseek-chat".to_string())
        );
        assert!(default_model_for_harness("not-a-harness").is_none());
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

        // Discovery applies the same override table.
        let models = discover_models_for_harness_in("claude", Some(&dir));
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

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovered_model_round_trips_through_serde() {
        let model = DiscoveredModel {
            id: "deepseek-v4-flash".into(),
            provider: Some("deepseek".into()),
            tier: ModelTier::Lower,
            is_default: true,
            source: "test".into(),
        };
        let json = serde_json::to_string(&model).unwrap();
        assert!(json.contains("\"tier\":\"lower\""));
        let decoded: DiscoveredModel = serde_json::from_str(&json).unwrap();
        assert_eq!(model, decoded);
    }
}
