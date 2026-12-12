//! Artifact barricade: structured JSON only, validated at the artifact edge.
//!
//! The verdict itself is always produced by the verified
//! `DefaultBarricadePolicy::evaluate_barricade`. This module only answers the
//! two factual predicates that gate needs: `schema_valid` and
//! `has_raw_prose`.

use crate::error::{Result, RuntimeError};
use morpheus_core::{BarricadeDecision, BarricadePolicy, DefaultBarricadePolicy, RefusalReason};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerFinding {
    pub file: String,
    pub line: u64,
    pub severity: String,
    pub invariant: String,
    pub repro: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerVerdict {
    pub verdict: String,
    pub findings: Vec<ReviewerFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifierArtifact {
    pub passed: bool,
    pub verifier: String,
    pub artifact_sha256: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BarricadeOutcome {
    pub decision: BarricadeDecision,
    pub value: Option<Value>,
    pub schema_valid: bool,
    pub has_raw_prose: bool,
}

impl BarricadeOutcome {
    pub fn refusal_reason(&self) -> Option<RefusalReason> {
        match self.decision {
            BarricadeDecision::Refused(reason) => Some(reason),
            _ => None,
        }
    }
}

/// Parse the whole input as one JSON value. Anything left over is prose.
///
/// One surrounding markdown fence is normalized away first. Models routinely
/// fence a structured artifact with ```json even when asked for bare JSON;
/// the fence is transport decoration, not prose. The fence must wrap the
/// *entire* artifact, so real prose around it is still refused.
pub fn parse_structured(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    parse_bare_json(trimmed).or_else(|| {
        fenced_json_body(trimmed).and_then(|body| parse_bare_json(body.trim()))
    })
}

fn parse_bare_json(trimmed: &str) -> Option<Value> {
    let mut deserializer = serde_json::Deserializer::from_str(trimmed);
    match Value::deserialize(&mut deserializer) {
        Ok(value) if deserializer.end().is_ok() => Some(value),
        _ => None,
    }
}

/// The body of exactly one fenced block that spans the whole input, with an
/// empty or `json` info string.
fn fenced_json_body(text: &str) -> Option<&str> {
    let first_line_end = text.find('\n')?;
    let opening = text[..first_line_end].trim_start();
    let fence = opening.chars().next()?;
    if fence != '`' && fence != '~' {
        return None;
    }
    let run = opening.chars().take_while(|ch| *ch == fence).count();
    if run < 3 {
        return None;
    }
    let info = opening[run..].trim();
    if !info.is_empty() && !info.eq_ignore_ascii_case("json") {
        return None;
    }
    // Locate the closing fence and require it to be the final non-empty line.
    let body_and_close = &text[first_line_end + 1..];
    let mut offset = 0usize;
    let mut close: Option<(usize, usize)> = None;
    for line in body_and_close.split_inclusive('\n') {
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && trimmed.chars().all(|ch| ch == fence)
            && trimmed.chars().count() >= run
        {
            close = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (close_start, close_end) = close?;
    if !body_and_close[close_end..].trim().is_empty() {
        return None;
    }
    Some(&body_and_close[..close_start])
}

/// True when the artifact contains anything that is not pure JSON.
pub fn has_raw_prose(raw: &str) -> bool {
    parse_structured(raw).is_none()
}

/// Validate a parsed artifact against a declared schema name.
pub fn validate_schema(value: &Value, schema: Option<&str>) -> bool {
    match schema {
        None => true,
        Some("reviewer_verdict") => {
            match serde_json::from_value::<ReviewerVerdict>(value.clone()) {
                Ok(verdict) => {
                    matches!(verdict.verdict.as_str(), "PASS" | "NEEDS_FIX")
                        && verdict.findings.iter().all(|finding| {
                            !finding.file.is_empty()
                                && !finding.severity.is_empty()
                                && !finding.invariant.is_empty()
                        })
                }
                Err(_) => false,
            }
        }
        Some("verifier_outcome") => {
            match serde_json::from_value::<VerifierArtifact>(value.clone()) {
                Ok(artifact) => {
                    !artifact.verifier.is_empty() && !artifact.artifact_sha256.is_empty()
                }
                Err(_) => false,
            }
        }
        Some(_) => false,
    }
}

/// Evaluate the barricade. A refusal is returned as a typed
/// `malformed_barricade_artifact` error.
pub fn evaluate_artifact(
    raw: &str,
    schema: Option<&str>,
    barricade_enabled: bool,
) -> Result<BarricadeOutcome> {
    let value = parse_structured(raw);
    let prose = value.is_none();
    let schema_valid = value
        .as_ref()
        .map(|value| validate_schema(value, schema))
        .unwrap_or(false);

    let decision =
        DefaultBarricadePolicy::evaluate_barricade(barricade_enabled, schema_valid, prose);
    let outcome = BarricadeOutcome {
        decision,
        value,
        schema_valid,
        has_raw_prose: prose,
    };
    match decision {
        BarricadeDecision::Refused(reason) => {
            let detail = if prose {
                "artifact contains raw prose outside JSON".to_string()
            } else {
                format!("artifact does not satisfy schema {:?}", schema)
            };
            Err(RuntimeError::refusal(reason, detail))
        }
        _ => Ok(outcome),
    }
}

/// Evaluate and return the structured value, refusing prose or schema drift.
pub fn require_structured(
    raw: &str,
    schema: Option<&str>,
    barricade_enabled: bool,
) -> Result<Value> {
    let outcome = evaluate_artifact(raw, schema, barricade_enabled)?;
    outcome.value.ok_or_else(|| {
        RuntimeError::MalformedBarricadeArtifact("artifact is not valid JSON".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_VERDICT: &str = r#"{
        "verdict": "NEEDS_FIX",
        "findings": [
            {"file": "src/lib.rs", "line": 12, "severity": "high",
             "invariant": "prefix never grows", "repro": "cargo test"}
        ]
    }"#;

    #[test]
    fn prose_is_refused_when_barricaded() {
        let err = evaluate_artifact(
            "## Review\n\nLooks mostly fine, but I would tighten the lock.\n",
            Some("reviewer_verdict"),
            true,
        )
        .unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::MalformedBarricadeArtifact)
        );
    }

    #[test]
    fn trailing_prose_around_json_is_refused() {
        let raw = format!("Here is my verdict:\n{GOOD_VERDICT}\nThanks!");
        let err = evaluate_artifact(&raw, Some("reviewer_verdict"), true).unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::MalformedBarricadeArtifact)
        );
    }

    #[test]
    fn structured_artifact_passes() {
        let outcome = evaluate_artifact(GOOD_VERDICT, Some("reviewer_verdict"), true).unwrap();
        assert_eq!(outcome.decision, BarricadeDecision::StructuredOnly);
        assert!(outcome.schema_valid);
        assert!(!outcome.has_raw_prose);
        let verdict: ReviewerVerdict = serde_json::from_value(outcome.value.unwrap()).unwrap();
        assert_eq!(verdict.verdict, "NEEDS_FIX");

        let verifier = r#"{"passed": true, "verifier": "cargo-test", "artifact_sha256": "00"}"#;
        let outcome = evaluate_artifact(verifier, Some("verifier_outcome"), true).unwrap();
        assert_eq!(outcome.decision, BarricadeDecision::StructuredOnly);
    }

    #[test]
    fn schema_drift_is_refused() {
        let raw = r#"{"verdict": "PASS"}"#;
        let err = evaluate_artifact(raw, Some("reviewer_verdict"), true).unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::MalformedBarricadeArtifact)
        );
    }

    #[test]
    fn one_surrounding_json_fence_is_transport_decoration() {
        for raw in [
            format!("```json\n{GOOD_VERDICT}\n```"),
            format!("~~~JSON\n{GOOD_VERDICT}\n~~~"),
            format!("```\n{GOOD_VERDICT}\n```"),
        ] {
            let outcome = evaluate_artifact(&raw, Some("reviewer_verdict"), true)
                .unwrap_or_else(|error| panic!("{raw:?}: {error}"));
            assert_eq!(outcome.decision, BarricadeDecision::StructuredOnly);
            assert!(outcome.schema_valid);
            assert!(!outcome.has_raw_prose);
        }
    }

    #[test]
    fn prose_or_extra_content_outside_the_fence_is_still_refused() {
        for raw in [
            format!("Here is my verdict:\n```json\n{GOOD_VERDICT}\n```"),
            format!("```json\n{GOOD_VERDICT}\n```\nThanks!"),
            format!("```rust\n{GOOD_VERDICT}\n```"),
            format!("```json\n{GOOD_VERDICT}\n```\n```json\n{GOOD_VERDICT}\n```"),
            format!("```json\n{GOOD_VERDICT}"),
        ] {
            let err = match evaluate_artifact(&raw, Some("reviewer_verdict"), true) {
                Err(error) => error,
                Ok(_) => panic!("accepted prose: {raw:?}"),
            };
            assert_eq!(
                err.refusal_reason(),
                Some(RefusalReason::MalformedBarricadeArtifact)
            );
        }
    }

    #[test]
    fn disabled_barricade_passes_prose_through() {
        let outcome = evaluate_artifact("plain prose", None, false).unwrap();
        assert_eq!(outcome.decision, BarricadeDecision::PassThrough);
        assert!(outcome.has_raw_prose);
    }
}
