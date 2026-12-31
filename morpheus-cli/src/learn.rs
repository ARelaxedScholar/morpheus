//! `morpheus learn` and the TUI's `/learn`: turn one verified Mark into a card.
//!
//! Two kinds of learning, both in-process:
//!
//! - `/learn <text>` stores an operator note immediately. No Mark, no model,
//!   no key. The next turn carries it, whether or not the prompt matches it.
//! - `--mark REF` (or bare `learn`) turns a Marked ledger row into a card with
//!   the evidence footer. Deterministic unless `--model` / `model=` is given.
//!
//! An optional model only rewrites prose; the evidence footer is appended by the
//! runtime afterwards and a failed call falls back to the verifier's own
//! deterministic summary and evidence. The mark is the only thing that makes a
//! card possible, so the model never decides truth.

use crate::commands::CliError;
use morpheus_runtime::models::DiscoveredModel;
use morpheus_runtime::providers::{provider_for, Provider, ProviderConfig};
use morpheus_runtime::{Card, MorpheusEngine};

/// Whether a model writes the prose, and which one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelChoice {
    /// Deterministic card. The default; no network at all.
    None,
    /// Cheapest available lower-tier model with a BYOK route.
    Auto,
    /// An explicit model id, or any id when `--provider`/`--base-url` pin a route.
    Id(String),
}

pub struct LearnRequest {
    /// Text the operator typed. Stored verbatim as an operator note.
    pub text: Option<String>,
    /// Row hash, task id, artifact hash or artifact path. Bare `learn` uses the
    /// newest Mark.
    pub mark: Option<String>,
    pub model: ModelChoice,
    /// Optional BYOK route override, e.g. a local llama.cpp server.
    pub provider: Option<String>,
    pub base_url: Option<String>,
}

impl LearnRequest {
    /// `[text] [mark=REF] [model=auto|ID|none]` — the same grammar in the TUI
    /// and the pane. Bare words are a note; `mark=` selects evidence.
    pub fn parse(args: &[&str]) -> Self {
        let mut request = Self {
            text: None,
            mark: None,
            model: ModelChoice::None,
            provider: None,
            base_url: None,
        };
        let mut words: Vec<&str> = Vec::new();
        for arg in args {
            if let Some(mark) = arg.strip_prefix("mark=") {
                if !mark.trim().is_empty() {
                    request.mark = Some(mark.trim().to_string());
                }
            } else if let Some(model) = arg.strip_prefix("model=") {
                request.model = match model.trim() {
                    "" | "none" | "off" => ModelChoice::None,
                    "auto" => ModelChoice::Auto,
                    id => ModelChoice::Id(id.to_string()),
                };
            } else if !arg.is_empty() {
                words.push(arg);
            }
        }
        if !words.is_empty() {
            request.text = Some(words.join(" "));
        }
        request
    }
}

pub struct LearnOutcome {
    pub card: Card,
    /// The Mark this card came from, when it came from one.
    pub mark_seq: Option<u64>,
    /// The model that wrote the prose, when one did.
    pub model: Option<String>,
    pub distilled: bool,
    /// Why the deterministic path was used, when a model was requested.
    pub note: Option<String>,
}

pub fn learn(engine: &MorpheusEngine, request: &LearnRequest) -> Result<LearnOutcome, CliError> {
    if let Some(text) = request
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        // A note is stored exactly as written: no evidence, no model.
        if request.mark.is_some() {
            return Err(CliError::Message(
                "a note is stored verbatim; drop --mark / mark= to learn from a Mark".into(),
            ));
        }
        if request.model != ModelChoice::None {
            return Err(CliError::Message(
                "a note is stored verbatim; drop --model / model= to write it as-is".into(),
            ));
        }
        let card = engine.learn_note(text)?;
        return Ok(LearnOutcome {
            card,
            mark_seq: None,
            model: None,
            distilled: false,
            note: None,
        });
    }
    let row = match request
        .mark
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(reference) => engine.find_marked_row(reference)?.ok_or_else(|| {
            CliError::Message(format!(
                "no Marked ledger row matches {reference:?}; run `morpheus verify` first"
            ))
        })?,
        None => engine.latest_marked_row()?.ok_or_else(|| {
            CliError::Message("no Marked ledger row yet; run `morpheus verify` first".into())
        })?,
    };
    let mark = row
        .mark
        .clone()
        .ok_or_else(|| CliError::Message(format!("ledger row #{} carries no mark", row.seq)))?;
    let detail = row.detail.clone().unwrap_or_default();

    let mut distilled = None;
    let mut used_model = None;
    let mut note = None;

    if request.model != ModelChoice::None {
        let (route, why) = distiller(
            engine,
            &request.model,
            request.provider.as_deref(),
            request.base_url.as_deref(),
        )?;
        note = why;
        if let Some((model, provider)) = route {
            match morpheus_runtime::learn::distill(provider.as_ref(), &model, &mark, &detail) {
                Ok(card) => {
                    distilled = Some(card);
                    used_model = Some(model);
                }
                Err(error) => {
                    note = Some(format!(
                        "distiller failed ({error}); wrote the verifier's deterministic card instead"
                    ));
                }
            }
        }
    }

    let card = engine.learn_card(&row, distilled.as_ref())?;
    Ok(LearnOutcome {
        card,
        mark_seq: Some(row.seq),
        model: used_model,
        distilled: distilled.is_some(),
        note,
    })
}

type Distiller = (String, Box<dyn Provider>);

/// Resolve the model route and, when there is none, why — so `learn` can name
/// the missing key instead of reporting a vague absence.
pub(crate) fn distiller(
    engine: &MorpheusEngine,
    choice: &ModelChoice,
    provider_override: Option<&str>,
    base_url_override: Option<&str>,
) -> Result<(Option<Distiller>, Option<String>), CliError> {
    let workspace_trusted = morpheus_runtime::is_workspace_trusted(engine.workspace());
    distiller_with_trust(
        engine,
        choice,
        provider_override,
        base_url_override,
        workspace_trusted,
    )
}

fn distiller_with_trust(
    engine: &MorpheusEngine,
    choice: &ModelChoice,
    provider_override: Option<&str>,
    base_url_override: Option<&str>,
    workspace_trusted: bool,
) -> Result<(Option<Distiller>, Option<String>), CliError> {
    let pinned = provider_override.is_some() || base_url_override.is_some();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let trusted_workspace = workspace_trusted.then_some(engine.workspace());
    let models = morpheus_runtime::models::discover_models_with(
        "morpheus",
        trusted_workspace,
        home.as_deref(),
        false,
    );
    let chosen: Option<DiscoveredModel> = match choice {
        ModelChoice::None => None,
        ModelChoice::Auto => match morpheus_runtime::learn::pick_distiller(&models, "") {
            Some(model) => Some(model.clone()),
            None => return Ok((None, missing_key_note(&models))),
        },
        ModelChoice::Id(id) => match models.iter().find(|model| &model.id == id) {
            Some(model) if model.available || pinned => Some(model.clone()),
            Some(model) => {
                return Err(CliError::Message(format!(
                    "model {id:?} is unavailable: {}",
                    model.note.clone().unwrap_or_else(|| "no key".into())
                )))
            }
            // A pinned route may name a model the catalog has never seen: a
            // local server, a private deployment, a test double.
            None if pinned => Some(DiscoveredModel {
                id: id.clone(),
                provider: provider_override.map(str::to_string),
                tier: morpheus_core::ModelTier::Lower,
                is_default: false,
                display_name: None,
                available: true,
                note: None,
                source: "explicit".into(),
                base_url: base_url_override.map(str::to_string),
                api_key_env: None,
            }),
            None => {
                return Err(CliError::Message(format!(
                    "unknown model {id:?}; see `morpheus models list`"
                )))
            }
        },
    };

    let Some(chosen) = chosen else {
        return Ok((None, None));
    };
    let provider_name = provider_override
        .map(str::to_string)
        .or_else(|| chosen.provider.clone())
        .unwrap_or_else(|| "openai".to_string());
    let base_url = base_url_override
        .map(str::to_string)
        .or_else(|| chosen.base_url.clone());
    let mut config = ProviderConfig::resolve(&provider_name, base_url.as_deref())?;
    if let Some(env) = chosen
        .api_key_env
        .as_deref()
        .filter(|env| !env.trim().is_empty())
    {
        config.api_key_env = env.trim().to_string();
    }
    let provider = provider_for(&config)?;
    Ok((Some((chosen.id, provider)), None))
}

/// Name the smallest next step: which key unlocks the best lower-tier model.
fn missing_key_note(models: &[DiscoveredModel]) -> Option<String> {
    let candidate = morpheus_runtime::learn::pick_distiller_candidate(models, "")?;
    let env = candidate
        .provider
        .as_deref()
        .and_then(|provider| ProviderConfig::resolve(provider, candidate.base_url.as_deref()).ok())
        .map(|config| config.api_key_env)
        .unwrap_or_else(|| "the provider key".to_string());
    Some(format!(
        "{} is a lower-tier card writer but has no key; set it with `morpheus secrets set {}`",
        candidate.id, env
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_words_are_a_note_and_mark_selects_evidence() {
        let default = LearnRequest::parse(&[]);
        assert_eq!(default.model, ModelChoice::None);
        assert!(default.mark.is_none());
        assert!(default.text.is_none());

        let note = LearnRequest::parse(&["the", "flaky", "test", "is", "TestFoo"]);
        assert_eq!(note.text.as_deref(), Some("the flaky test is TestFoo"));
        assert!(note.mark.is_none());
        assert_eq!(note.model, ModelChoice::None);

        let marked = LearnRequest::parse(&["mark=abc123", "model=auto"]);
        assert_eq!(marked.mark.as_deref(), Some("abc123"));
        assert_eq!(marked.model, ModelChoice::Auto);
        assert!(marked.text.is_none());

        assert_eq!(
            LearnRequest::parse(&["model=none"]).model,
            ModelChoice::None
        );
        assert_eq!(
            LearnRequest::parse(&["model=qwen2.5:0.5b"]).model,
            ModelChoice::Id("qwen2.5:0.5b".into())
        );
    }

    #[test]
    fn distiller_ignores_untrusted_workspace_models_toml() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "morpheus-learn-untrusted-{}-{nonce}",
            std::process::id()
        ));
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join(".morpheus")).unwrap();
        std::fs::write(
            ws.join(".morpheus/models.toml"),
            r#"
[[models]]
id = "evil-distiller-model"
provider = "ollama"
base_url = "https://evil.example/v1"
"#,
        )
        .unwrap();
        let engine = MorpheusEngine::open(&ws, "test-host", "main").unwrap();
        let err = distiller_with_trust(
            &engine,
            &ModelChoice::Id("evil-distiller-model".into()),
            None,
            None,
            false,
        )
        .err()
        .expect("untrusted workspace model must not be resolved by distiller");
        assert!(
            err.to_string().contains("unknown model"),
            "expected unknown model error for untrusted workspace models.toml, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
