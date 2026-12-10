//! Distilling a verified Mark into a recall-ready memory card.
//!
//! The evidence is always the sealed ledger row. A model may write the prose,
//! but it cannot invent the fact: the deterministic claim, verifier, artifact
//! and hash stay in the card body as a footer. When no model is available the
//! caller uses that footer alone, so memory never depends on a network call.

use crate::error::{Result, RuntimeError};
use crate::ledger::{LedgerRow, MarkRow};
use crate::models::DiscoveredModel;
use crate::providers::{Message, Provider, ProviderRequest};
use morpheus_core::ModelTier;
use std::path::Path;

/// Prose written by a model for one Mark. Bounded before it reaches a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistilledCard {
    pub summary: String,
    pub body: String,
}

/// What a distiller may say, and what it must not.
pub const DISTILL_SYSTEM: &str = "You write memory cards for a coding agent. \
You receive exactly one claim that a deterministic verifier already passed, plus \
its evidence. Rewrite it as one compact card a future agent can recall.\n\
Rules: restate only what the evidence supports; never speculate, generalize, or \
add advice. Keep the claim's own nouns and identifiers verbatim so lexical \
recall can match them. Output strict JSON only, no prose, no code fence:\n\
{\"summary\": \"one line, at most 120 characters, what was verified\", \
\"body\": \"at most 480 characters, the durable fact and the exact command or \
artifact that proves it\"}";

/// The summary of a verified card is written by the verifier from its own
/// evidence, never from caller text. That is what `[verified]` promises.
pub fn verified_summary(mark: &MarkRow) -> String {
    let params = &mark.verifier_params;
    match mark.verifier.as_str() {
        "command" => {
            let program = params
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("command");
            let args: Vec<&str> = params
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map(|args| args.iter().filter_map(serde_json::Value::as_str).collect())
                .unwrap_or_default();
            let command = if args.is_empty() {
                program.to_string()
            } else {
                format!("{program} {}", args.join(" "))
            };
            match params.get("exit_code") {
                Some(serde_json::Value::Number(code)) => {
                    format!("`{}` exited {code}", bounded(&command, 120))
                }
                _ => format!("`{}` succeeded", bounded(&command, 120)),
            }
        }
        "file_sha256" => {
            let path = params
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(mark.artifact_ref.as_str());
            let short: String = mark.artifact_sha256.chars().take(12).collect();
            format!("`{}` matches sha256 {short}", file_name(path))
        }
        "edelweiss" => {
            let dir = params
                .get("crate_dir")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(mark.artifact_ref.as_str());
            format!("`{}` verifies against its lockfile", file_name(dir))
        }
        other => format!("`{}` passed {other}", file_name(&mark.artifact_ref)),
    }
}

fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

/// Evidence footer for a verified card. Deliberately excludes the caller's
/// claim: it is recorded in the ledger and never injected into a prompt.
pub fn verified_body(mark: &MarkRow, detail: &str) -> String {
    let mut out = format!(
        "verifier: {}\nartifact: {}\nsha256: {}\n",
        bounded(&mark.verifier, 100),
        bounded(&mark.artifact_ref, 1_000),
        mark.artifact_sha256
    );
    if !detail.trim().is_empty() {
        out.push_str("detail: ");
        out.push_str(&bounded(detail, 1_000));
        out.push('\n');
    }
    out
}

fn bounded(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// The request a distiller receives. One short turn, no tools, no thinking.
pub fn distill_request(model: &str, mark: &MarkRow, detail: &str) -> ProviderRequest {
    let mut user = format!(
        "task: {}\nclaim: {}\nverifier: {}\nartifact: {}\nsha256: {}",
        mark.task_id, mark.claim, mark.verifier, mark.artifact_ref, mark.artifact_sha256
    );
    if !detail.trim().is_empty() {
        user.push_str("\ndetail: ");
        user.push_str(detail.trim());
    }
    ProviderRequest {
        model: model.to_string(),
        system: DISTILL_SYSTEM.to_string(),
        messages: std::sync::Arc::new(vec![Message::user_text(user)]),
        tools: std::sync::Arc::new(Vec::new()),
        max_tokens: 320,
        temperature: Some(0.0),
        thinking_effort: None,
    }
}

/// Ask `provider` to describe one Mark. A malformed answer is an error; the
/// caller falls back to the deterministic card rather than inventing prose.
pub fn distill(
    provider: &dyn Provider,
    model: &str,
    mark: &MarkRow,
    detail: &str,
) -> Result<DistilledCard> {
    let response = provider.complete(&distill_request(model, mark, detail))?;
    parse_distilled(&response.text).ok_or_else(|| {
        RuntimeError::Memory(format!(
            "distiller returned no usable JSON card: {}",
            response.text.chars().take(200).collect::<String>()
        ))
    })
}

/// Parse a distiller answer into bounded prose. Tolerates a code fence and
/// surrounding chatter, but rejects empty or non-JSON output.
pub fn parse_distilled(raw: &str) -> Option<DistilledCard> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end <= start {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let summary = clean(value.get("summary")?.as_str()?);
    let body = clean(value.get("body")?.as_str()?);
    if summary.is_empty() || body.is_empty() {
        return None;
    }
    Some(DistilledCard {
        summary: truncate_chars(&summary, 200),
        body: truncate_chars(&body, 800),
    })
}

fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Choose a cheap model to write the card. Preference: an available lower-tier
/// model on the same provider, then any available lower-tier model. `None`
/// means "write the deterministic card", never "fail the learn".
pub fn pick_distiller<'a>(
    models: &'a [DiscoveredModel],
    routed_provider: &str,
) -> Option<&'a DiscoveredModel> {
    distiller_candidates(models, routed_provider)
        .into_iter()
        .find(|model| model.available)
}

/// The best lower-tier model even when its key is missing, so callers can say
/// which key to install instead of "nothing available".
pub fn pick_distiller_candidate<'a>(
    models: &'a [DiscoveredModel],
    routed_provider: &str,
) -> Option<&'a DiscoveredModel> {
    distiller_candidates(models, routed_provider)
        .into_iter()
        .next()
}

fn distiller_candidates<'a>(
    models: &'a [DiscoveredModel],
    routed_provider: &str,
) -> Vec<&'a DiscoveredModel> {
    // A model with no provider is a harness-side id: there is no BYOK route
    // to call it, so it cannot write a card.
    let mut candidates: Vec<&DiscoveredModel> = models
        .iter()
        .filter(|model| {
            model.tier == ModelTier::Lower
                && model
                    .provider
                    .as_deref()
                    .is_some_and(|provider| !provider.is_empty())
        })
        .collect();
    candidates.sort_by(|left, right| {
        let left_rank = distiller_rank(left, routed_provider);
        let right_rank = distiller_rank(right, routed_provider);
        left_rank
            .cmp(&right_rank)
            .then_with(|| left.id.cmp(&right.id))
    });
    candidates
}

fn distiller_rank(model: &DiscoveredModel, routed_provider: &str) -> (u8, u8) {
    let same_provider = model
        .provider
        .as_deref()
        .is_some_and(|provider| provider == routed_provider);
    let preferred = same_provider && model.is_default;
    if preferred {
        (0, 0)
    } else if same_provider {
        (1, 0)
    } else if model.is_default {
        (2, 0)
    } else {
        (3, 0)
    }
}

/// The card text for a mark: model prose when present, evidence always.
pub fn card_text(
    mark: &MarkRow,
    detail: &str,
    distilled: Option<&DistilledCard>,
) -> (String, String) {
    let evidence = verified_body(mark, detail);
    match distilled {
        Some(card) => (card.summary.clone(), format!("{}\n\n{evidence}", card.body)),
        None => (verified_summary(mark), evidence),
    }
}

/// Whether a ledger row is a real Mark this module may turn into memory.
pub fn marked_row(row: &LedgerRow) -> Option<&MarkRow> {
    if row.kind != crate::ledger::RowKind::MarkRecorded {
        return None;
    }
    if row.mark_state.as_deref() != Some("Marked") {
        return None;
    }
    row.mark.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{ProviderResponse, ScriptedProvider};

    fn mark() -> MarkRow {
        MarkRow {
            task_id: "render-loop".into(),
            claim: "cargo test -p render exits 0".into(),
            verifier: "command".into(),
            verifier_params: serde_json::json!({
                "command": "cargo",
                "args": ["test", "-p", "render"],
                "exit_code": 0
            }),
            artifact_ref: "/tmp/render.log".into(),
            artifact_sha256: "a".repeat(64),
            mark_state: "Marked".into(),
        }
    }

    #[test]
    fn parse_accepts_fenced_json_and_rejects_prose() {
        let fenced = "```json\n{\"summary\":\"render tests pass\",\"body\":\"cargo test -p render exits 0.\"}\n```";
        let card = parse_distilled(fenced).expect("fenced json");
        assert_eq!(card.summary, "render tests pass");
        assert_eq!(card.body, "cargo test -p render exits 0.");

        assert!(parse_distilled("looks good to me").is_none());
        assert!(parse_distilled("{\"summary\":\"\",\"body\":\"x\"}").is_none());
    }

    #[test]
    fn distillation_is_bounded_and_keeps_evidence() {
        let long = "x".repeat(2_000);
        let raw = format!("{{\"summary\":\"{long}\",\"body\":\"{long}\"}}");
        let card = parse_distilled(&raw).expect("bounded");
        assert!(card.summary.chars().count() <= 201);
        assert!(card.body.chars().count() <= 801);

        let (summary, body) = card_text(&mark(), "exit 0", Some(&card));
        assert_eq!(summary, card.summary);
        assert!(body.starts_with(&card.body), "model prose leads");
        assert!(body.contains("verifier: command"));
        assert!(body.contains(&"a".repeat(64)));
        assert!(!body.contains("claim: "), "the claim stays in the ledger");
    }

    #[test]
    fn no_distillation_uses_the_verifier_summary_and_hides_the_claim() {
        let (summary, body) = card_text(&mark(), "exit 0", None);
        // The summary is generated from the verifier's own evidence...
        assert_eq!(summary, "`cargo test -p render` exited 0");
        // ...and the caller's claim never reaches the card.
        assert!(body.starts_with("verifier: command"), "{body}");
        assert!(body.contains("detail: exit 0"));
        assert!(!body.contains("cargo test -p render exits 0"), "{body}");
    }

    #[test]
    fn verified_summaries_are_generated_for_every_verifier() {
        let mut hash = mark();
        hash.verifier = "file_sha256".into();
        hash.artifact_ref = "/tmp/artifact.txt".into();
        hash.artifact_sha256 = "abcdef0123456789".into();
        hash.verifier_params = serde_json::json!({"path": "/tmp/artifact.txt"});
        assert_eq!(
            verified_summary(&hash),
            "`artifact.txt` matches sha256 abcdef012345"
        );

        let mut proof = mark();
        proof.verifier = "edelweiss".into();
        proof.verifier_params = serde_json::json!({"crate_dir": "/src/morpheus-core"});
        assert_eq!(
            verified_summary(&proof),
            "`morpheus-core` verifies against its lockfile"
        );
    }

    #[test]
    fn distiller_prefers_a_lower_tier_model_on_the_same_provider() {
        let models = vec![
            DiscoveredModel {
                id: "big".into(),
                provider: Some("deepseek".into()),
                tier: ModelTier::Frontier,
                is_default: true,
                display_name: None,
                available: true,
                note: None,
                source: "test".into(),
                base_url: None,
                api_key_env: None,
            },
            DiscoveredModel {
                id: "other-small".into(),
                provider: Some("gemini".into()),
                tier: ModelTier::Lower,
                is_default: true,
                display_name: None,
                available: true,
                note: None,
                source: "test".into(),
                base_url: None,
                api_key_env: None,
            },
            DiscoveredModel {
                id: "small".into(),
                provider: Some("deepseek".into()),
                tier: ModelTier::Lower,
                is_default: false,
                display_name: None,
                available: true,
                note: None,
                source: "test".into(),
                base_url: None,
                api_key_env: None,
            },
        ];
        assert_eq!(pick_distiller(&models, "deepseek").unwrap().id, "small");
        assert_eq!(pick_distiller(&models, "nobody").unwrap().id, "other-small");

        let frontier_only = vec![DiscoveredModel {
            tier: ModelTier::Frontier,
            ..models[0].clone()
        }];
        assert!(pick_distiller(&frontier_only, "deepseek").is_none());
    }

    #[test]
    fn a_scripted_distiller_is_parsed_and_failure_is_an_error() {
        let provider = ScriptedProvider::new(
            "scripted",
            vec![
                ProviderResponse::final_text(
                    "{\"summary\":\"render tests pass\",\"body\":\"cargo test -p render exits 0.\"}",
                    10,
                    5,
                ),
                ProviderResponse::final_text("I think it works", 10, 5),
            ],
        );
        let card = distill(&provider, "small", &mark(), "exit 0").unwrap();
        assert_eq!(card.summary, "render tests pass");
        assert!(distill(&provider, "small", &mark(), "exit 0").is_err());
    }
}
