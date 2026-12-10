//! `morpheus learn` and the TUI's `/learn`: turn one verified Mark into a card.
//!
//! Deterministic by default. When a small model is available it rewrites the
//! prose, but the evidence footer (claim, verifier, artifact, hash) is always
//! appended afterwards and a failed call falls back to the claim verbatim. The
//! mark itself is the only thing that makes a card possible; the model never
//! decides whether something is true.

use crate::commands::CliError;
use morpheus_runtime::providers::{provider_for, Provider, ProviderConfig};
use morpheus_runtime::{Card, MorpheusEngine};

pub struct LearnRequest {
    /// Row hash, task id, artifact hash or artifact path. Newest Mark by default.
    pub mark: Option<String>,
    /// Model that writes the prose. Cheapest available lower tier by default.
    pub model: Option<String>,
    /// Skip the model entirely and keep the claim as the summary.
    pub no_model: bool,
}

impl LearnRequest {
    /// `[mark] [model=ID|nomodel]` — the same grammar everywhere.
    pub fn parse(args: &[&str]) -> Self {
        let mut request = Self {
            mark: None,
            model: None,
            no_model: false,
        };
        for arg in args {
            if matches!(*arg, "nomodel" | "--no-model" | "no-model") {
                request.no_model = true;
            } else if let Some(model) = arg.strip_prefix("model=") {
                if !model.is_empty() {
                    request.model = Some(model.to_string());
                }
            } else if !arg.is_empty() {
                request.mark = Some(arg.to_string());
            }
        }
        request
    }
}

pub struct LearnOutcome {
    pub card: Card,
    pub mark_seq: u64,
    /// The model that wrote the prose, when one did.
    pub model: Option<String>,
    pub distilled: bool,
    /// Why the deterministic path was used, when it was.
    pub note: Option<String>,
}

pub fn learn(engine: &MorpheusEngine, request: &LearnRequest) -> Result<LearnOutcome, CliError> {
    let row = match request.mark.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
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

    if !request.no_model {
        let (route, why) = distiller(engine, request.model.as_deref())?;
        note = why;
        if let Some((model, provider)) = route {
            match morpheus_runtime::learn::distill(provider.as_ref(), &model, &mark, &detail) {
                Ok(card) => {
                    distilled = Some(card);
                    used_model = Some(model);
                }
                Err(error) => {
                    note = Some(format!(
                        "distiller failed ({error}); kept the claim verbatim"
                    ));
                }
            }
        }
    }

    let card = engine.learn_card(&row, distilled.as_ref())?;
    Ok(LearnOutcome {
        card,
        mark_seq: row.seq,
        model: used_model,
        distilled: distilled.is_some(),
        note,
    })
}

type Distiller = (String, Box<dyn Provider>);

/// Resolve the model route and, when there is none, why — so `learn` can name
/// the missing key instead of reporting a vague absence.
fn distiller(
    engine: &MorpheusEngine,
    requested: Option<&str>,
) -> Result<(Option<Distiller>, Option<String>), CliError> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let models = morpheus_runtime::models::discover_models_with(
        "morpheus",
        Some(engine.workspace()),
        home.as_deref(),
        false,
    );
    let chosen = match requested.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => {
            let model = models.iter().find(|model| model.id == id).ok_or_else(|| {
                CliError::Message(format!(
                    "unknown model {id:?}; see `morpheus models list`"
                ))
            })?;
            if !model.available {
                return Err(CliError::Message(format!(
                    "model {id:?} is unavailable: {}",
                    model.note.clone().unwrap_or_else(|| "no key".into())
                )));
            }
            model.clone()
        }
        None => match morpheus_runtime::learn::pick_distiller(&models, "") {
            Some(model) => model.clone(),
            None => return Ok((None, missing_key_note(&models))),
        },
    };
    let provider_name = chosen
        .provider
        .clone()
        .unwrap_or_else(|| "openai".to_string());
    let mut config = ProviderConfig::resolve(&provider_name, chosen.base_url.as_deref())?;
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

/// Name the smallest next step: which key unlocks the cheapest model.
fn missing_key_note(models: &[morpheus_runtime::models::DiscoveredModel]) -> Option<String> {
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
