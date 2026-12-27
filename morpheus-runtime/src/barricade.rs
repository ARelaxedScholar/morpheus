//! Artifact barricade: structured JSON only, validated at the artifact edge.
//!
//! The verdict itself is always produced by the verified
//! `DefaultBarricadePolicy::evaluate_barricade`. This module answers the two
//! factual predicates that policy needs - `schema_valid` and `has_raw_prose` -
//! and provides one deterministic extraction/normalization path for the
//! reviewer verdict artifact.
//!
//! A reviewer verdict is *not* free-form prose. It is one unambiguous
//! `ReviewerVerdict` JSON object. Transport decoration around that object (a
//! markdown fence, a sentence before it) is tolerated and stripped; prose with
//! no verdict, conflicting verdicts, and findings missing required fields are
//! still refused.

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

impl ReviewerFinding {
    /// Canonical priority tier (`P0`..`P3`), preferring explicit `priority`
    /// and otherwise mapping `severity` (`critical`->`P0`, `high`->`P1`,
    /// `medium`->`P2`, `low`/`info`->`P3`).
    pub fn effective_priority(&self) -> &'static str {
        if let Some(raw) = self.priority.as_deref() {
            if let Some(canon) = canonical_priority(raw) {
                return canon;
            }
        }
        match self.severity.trim().to_ascii_lowercase().as_str() {
            "p0" | "critical" | "blocker" | "sev0" | "s0" => "P0",
            "p1" | "high" | "major" | "error" | "sev1" | "s1" => "P1",
            "p2" | "medium" | "moderate" | "warning" | "warn" | "sev2" | "s2" => "P2",
            "p3" | "low" | "minor" | "info" | "nit" | "sev3" | "s3" => "P3",
            _ => "P2",
        }
    }

    /// Numeric sort rank for [`Self::effective_priority`] (`P0` = 0 .. `P3` = 3).
    pub fn priority_rank(&self) -> u8 {
        match self.effective_priority() {
            "P0" => 0,
            "P1" => 1,
            "P2" => 2,
            _ => 3,
        }
    }
}

fn canonical_priority(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "P0" => Some("P0"),
        "P1" => Some("P1"),
        "P2" => Some("P2"),
        "P3" => Some("P3"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerVerdict {
    pub verdict: String,
    pub findings: Vec<ReviewerFinding>,
}

/// Strict JSON Schema for [`ReviewerVerdict`], suitable for native harness
/// structured-output flags (`claude --json-schema`, `codex --output-schema`).
pub fn reviewer_verdict_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["verdict", "findings"],
        "additionalProperties": false,
        "properties": {
            "verdict": {
                "type": "string",
                "enum": ["PASS", "NEEDS_FIX"]
            },
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["file", "line", "severity", "invariant", "repro"],
                    "additionalProperties": false,
                    "properties": {
                        "file": { "type": "string" },
                        "line": { "type": "integer", "minimum": 0 },
                        "severity": { "type": "string" },
                        "invariant": { "type": "string" },
                        "repro": { "type": "string" }
                    }
                }
            }
        }
    })
}

/// Strict JSON Schema for ranked P0-P3 [`ReviewerVerdict`] sweeps (used by `/review`).
pub fn ranked_reviewer_verdict_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["verdict", "findings"],
        "additionalProperties": false,
        "properties": {
            "verdict": {
                "type": "string",
                "enum": ["PASS", "NEEDS_FIX"]
            },
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["file", "line", "severity", "invariant", "repro", "priority", "confidence"],
                    "additionalProperties": false,
                    "properties": {
                        "file": { "type": "string" },
                        "line": { "type": "integer", "minimum": 0 },
                        "severity": { "type": "string" },
                        "invariant": { "type": "string" },
                        "repro": { "type": "string" },
                        "priority": { "type": "string", "enum": ["P0", "P1", "P2", "P3"] },
                        "confidence": { "type": "integer", "minimum": 0, "maximum": 100 },
                        "suggestion": { "type": "string" }
                    }
                }
            }
        }
    })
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
    parse_bare_json(trimmed)
        .or_else(|| fenced_json_body(trimmed).and_then(|body| parse_bare_json(body.trim())))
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

/// Canonical verdict spelling. Casing and separator drift do not change the
/// meaning (`pass`, `Needs_Fix`, `NEEDS-FIX` all normalize), but an unknown
/// value is still an invalid artifact.
fn canonical_verdict(raw: &str) -> Option<&'static str> {
    let normalized: String = raw
        .trim()
        .chars()
        .map(|ch| match ch {
            '-' | ' ' => '_',
            other => other.to_ascii_uppercase(),
        })
        .collect();
    match normalized.as_str() {
        "PASS" => Some("PASS"),
        "NEEDS_FIX" => Some("NEEDS_FIX"),
        _ => None,
    }
}

/// `line` is a location, not a schema-critical field: accept a number or a
/// numeric string, and default a missing/unparsable value to `0`.
fn coerce_line(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn required_finding_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
) -> std::result::Result<String, String> {
    match object.get(field) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Some(Value::String(_)) | None => Err(format!("reviewer finding is missing {field:?}")),
        Some(_) => Err(format!("reviewer finding {field:?} must be a string")),
    }
}

fn normalize_finding(value: &Value) -> std::result::Result<ReviewerFinding, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "reviewer finding must be a JSON object".to_string())?;
    let file = required_finding_field(object, "file")?;
    let severity = required_finding_field(object, "severity")?;
    let invariant = required_finding_field(object, "invariant")?;
    let line = coerce_line(object.get("line"));
    let repro = match object.get("repro") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err(format!("reviewer finding {file:?} repro must be a string")),
    };
    let priority = match object.get("priority") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else if let Some(canon) = canonical_priority(trimmed) {
                Some(canon.to_string())
            } else {
                return Err(format!(
                    "reviewer finding {file:?} priority must be P0..P3, got {trimmed:?}"
                ));
            }
        }
        Some(_) => {
            return Err(format!(
                "reviewer finding {file:?} priority must be a string"
            ))
        }
    };
    let confidence = match object.get("confidence") {
        None | Some(Value::Null) => None,
        Some(Value::Number(num)) => {
            if let Some(u) = num.as_u64() {
                if u <= 100 {
                    Some(u as u8)
                } else {
                    return Err(format!(
                        "reviewer finding {file:?} confidence must be 0..=100, got {u}"
                    ));
                }
            } else if let Some(f) = num.as_f64() {
                if (0.0..=1.0).contains(&f) {
                    Some((f * 100.0).round().clamp(0.0, 100.0) as u8)
                } else if (0.0..=100.0).contains(&f) {
                    Some(f.round().clamp(0.0, 100.0) as u8)
                } else {
                    return Err(format!(
                        "reviewer finding {file:?} confidence out of range: {f}"
                    ));
                }
            } else {
                return Err(format!(
                    "reviewer finding {file:?} confidence must be a number in 0..=100"
                ));
            }
        }
        Some(_) => {
            return Err(format!(
                "reviewer finding {file:?} confidence must be a number"
            ))
        }
    };
    let suggestion = match object.get("suggestion") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => {
            return Err(format!(
                "reviewer finding {file:?} suggestion must be a string"
            ))
        }
    };
    Ok(ReviewerFinding {
        file,
        line,
        severity,
        invariant,
        repro,
        priority,
        confidence,
        suggestion,
    })
}

/// Normalize one JSON object that carries a `verdict` field.
///
/// The caller decides whether this object is the artifact's top-level object;
/// this function only validates the verdict and its findings. `Ok(None)` means
/// the object has no `verdict` key at all. An `Err` means it claims to be one
/// but is not a valid artifact.
fn normalize_verdict_object(
    object: &serde_json::Map<String, Value>,
) -> std::result::Result<Option<ReviewerVerdict>, String> {
    let Some(raw_verdict) = object.get("verdict") else {
        return Ok(None);
    };
    // An object that claims a `verdict` key is a verdict candidate. A
    // non-string value is an invalid candidate, never a non-verdict object:
    // silently ignoring it would let a malformed verdict ride alongside a
    // valid one.
    let Some(raw_verdict) = raw_verdict.as_str() else {
        return Err("reviewer verdict must be a string".to_string());
    };
    let verdict = canonical_verdict(raw_verdict)
        .ok_or_else(|| format!("unsupported reviewer verdict {raw_verdict:?}"))?;
    let findings = match object.get("findings") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut findings = Vec::with_capacity(items.len());
            for item in items {
                findings.push(normalize_finding(item)?);
            }
            findings
        }
        Some(_) => return Err("reviewer findings must be an array".to_string()),
    };
    Ok(Some(ReviewerVerdict {
        verdict: verdict.to_string(),
        findings,
    }))
}

/// Reject any verdict-shaped object nested below the artifact's top level.
///
/// The schema puts exactly one `verdict` at the top level. A nested
/// `{"verdict": ...}` - valid or not - is schema drift and must poison the
/// artifact rather than be silently skipped. The nested object is validated
/// first so an invalid nested verdict reports its actual defect (non-string
/// value, unknown verdict, malformed findings).
fn reject_nested_verdicts(value: &Value) -> std::result::Result<(), String> {
    match value {
        Value::Object(object) => {
            if object.contains_key("verdict") {
                normalize_verdict_object(object)?;
                return Err("nested reviewer verdict object is not allowed".to_string());
            }
            for nested in object.values() {
                reject_nested_verdicts(nested)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                reject_nested_verdicts(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Normalize one JSON value into a verdict when it is a top-level object
/// carrying a `verdict` field.
///
/// `Ok(None)` means this value is not a verdict candidate at all. An `Err`
/// means it claims to be one (at the top level or nested anywhere inside it)
/// but is not a valid artifact.
fn normalize_verdict_value(value: &Value) -> std::result::Result<Option<ReviewerVerdict>, String> {
    match value {
        Value::Object(object) => {
            let verdict = normalize_verdict_object(object)?;
            for nested in object.values() {
                reject_nested_verdicts(nested)?;
            }
            Ok(verdict)
        }
        // The brace scanner starts at `{`, so an array only reaches here from
        // `validate_schema`. It can still carry a nested verdict object.
        Value::Array(items) => {
            for item in items {
                reject_nested_verdicts(item)?;
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// True when `rest` begins an object whose first key is `verdict`.
///
/// Used only after deserialization failed: a malformed verdict-shaped object
/// (trailing comma, truncation) must poison the artifact instead of being
/// skipped as if it were prose.
fn starts_verdict_object(rest: &str) -> bool {
    let Some(rest) = rest.strip_prefix('{') else {
        return false;
    };
    let Some(rest) = rest.trim_start().strip_prefix('"') else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("verdict") else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('"') else {
        return false;
    };
    rest.trim_start().starts_with(':')
}

fn verdict_key(verdict: &ReviewerVerdict) -> (String, String) {
    (
        verdict.verdict.clone(),
        serde_json::to_string(&verdict.findings).unwrap_or_default(),
    )
}

/// Extract exactly one reviewer verdict from raw model output.
///
/// The scan is deterministic and offset-advancing: every top-level JSON value
/// in the text is considered, including bare objects, fenced objects, and
/// objects surrounded by prose. Objects without a `verdict` key are ignored;
/// any object that carries one must be a valid verdict (a non-string value,
/// an unknown verdict, or a malformed finding is an error). Duplicate
/// identical verdicts collapse to one candidate. Zero candidates is
/// `Ok(None)` (the caller decides whether that is prose); more than one
/// distinct candidate, or any invalid candidate, is an error.
pub fn extract_reviewer_verdict(raw: &str) -> std::result::Result<Option<ReviewerVerdict>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let mut candidates: Vec<ReviewerVerdict> = Vec::new();
    let mut first_error: Option<String> = None;
    let mut offset = 0usize;
    while offset < text.len() {
        let Some(relative) = text[offset..].find('{') else {
            break;
        };
        let start = offset + relative;
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let consumed = stream.byte_offset();
                match normalize_verdict_value(&value) {
                    Ok(Some(verdict)) => {
                        let key = verdict_key(&verdict);
                        if !candidates
                            .iter()
                            .any(|candidate| verdict_key(candidate) == key)
                        {
                            candidates.push(verdict);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
                offset = if consumed > 0 {
                    start + consumed
                } else {
                    start + 1
                };
            }
            _ => {
                // A fragment that looks like a verdict object but does not
                // parse (trailing comma, truncation) is an invalid verdict,
                // not prose to skip. Skipping it would let `{"verdict":"PASS"}`
                // mask a broken second verdict.
                if first_error.is_none() && starts_verdict_object(&text[start..]) {
                    first_error = Some("malformed reviewer verdict JSON".to_string());
                }
                offset = start + 1;
            }
        }
    }
    // An invalid candidate poisons the whole artifact even when a valid
    // verdict co-occurs. Returning the valid candidate would let a reviewer
    // smuggle a malformed read past the barricade.
    if let Some(error) = first_error {
        return Err(error);
    }
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.pop()),
        _ => Err("ambiguous reviewer verdict".to_string()),
    }
}

/// Validate a parsed artifact against a declared schema name.
pub fn validate_schema(value: &Value, schema: Option<&str>) -> bool {
    match schema {
        None => true,
        Some("reviewer_verdict") => {
            matches!(normalize_verdict_value(value), Ok(Some(_)))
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

fn refusal(
    barricade_enabled: bool,
    schema_valid: bool,
    prose: bool,
    detail: String,
) -> Result<BarricadeOutcome> {
    let decision =
        DefaultBarricadePolicy::evaluate_barricade(barricade_enabled, schema_valid, prose);
    match decision {
        BarricadeDecision::Refused(reason) => Err(RuntimeError::refusal(reason, detail)),
        _ => Ok(BarricadeOutcome {
            decision,
            value: None,
            schema_valid,
            has_raw_prose: prose,
        }),
    }
}

/// A reviewer artifact is one unambiguous verdict object. Prose around that
/// object is stripped as transport decoration; prose with no verdict,
/// conflicting verdicts, and invalid findings are refused.
fn evaluate_reviewer_verdict(raw: &str, barricade_enabled: bool) -> Result<BarricadeOutcome> {
    match extract_reviewer_verdict(raw) {
        Ok(Some(verdict)) => {
            // Serialize the canonical shape so every caller sees the same
            // spelling and the same defaults (`findings: []`, `repro: ""`).
            let value = serde_json::to_value(&verdict)?;
            let decision =
                DefaultBarricadePolicy::evaluate_barricade(barricade_enabled, true, false);
            match decision {
                BarricadeDecision::Refused(reason) => Err(RuntimeError::refusal(
                    reason,
                    "artifact does not satisfy schema \"reviewer_verdict\"".to_string(),
                )),
                _ => Ok(BarricadeOutcome {
                    decision,
                    value: Some(value),
                    schema_valid: true,
                    has_raw_prose: false,
                }),
            }
        }
        Ok(None) => {
            let prose = parse_structured(raw).is_none();
            let detail = if prose {
                "artifact contains raw prose outside JSON".to_string()
            } else {
                "artifact does not satisfy schema \"reviewer_verdict\": no verdict object"
                    .to_string()
            };
            refusal(barricade_enabled, false, prose, detail)
        }
        Err(error) => refusal(
            barricade_enabled,
            false,
            true,
            format!("artifact does not satisfy schema \"reviewer_verdict\": {error}"),
        ),
    }
}

/// Evaluate the barricade. A refusal is returned as a typed
/// `malformed_barricade_artifact` error.
pub fn evaluate_artifact(
    raw: &str,
    schema: Option<&str>,
    barricade_enabled: bool,
) -> Result<BarricadeOutcome> {
    if schema == Some("reviewer_verdict") {
        return evaluate_reviewer_verdict(raw, barricade_enabled);
    }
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
    fn trailing_prose_around_one_verdict_is_extracted() {
        // Intentional policy: prose around a single unambiguous verdict is
        // transport decoration, not a second artifact.
        let raw = format!("Here is my verdict:\n{GOOD_VERDICT}\nThanks!");
        let outcome = evaluate_artifact(&raw, Some("reviewer_verdict"), true).unwrap();
        assert_eq!(outcome.decision, BarricadeDecision::StructuredOnly);
        assert!(outcome.schema_valid);
        assert!(!outcome.has_raw_prose);
        let verdict: ReviewerVerdict = serde_json::from_value(outcome.value.unwrap()).unwrap();
        assert_eq!(verdict.verdict, "NEEDS_FIX");
    }

    #[test]
    fn conflicting_verdicts_are_refused() {
        let raw = format!("```json\n{GOOD_VERDICT}\n```\n```json\n{{\"verdict\":\"PASS\"}}\n```");
        let err = evaluate_artifact(&raw, Some("reviewer_verdict"), true).unwrap_err();
        assert_eq!(
            err.refusal_reason(),
            Some(RefusalReason::MalformedBarricadeArtifact)
        );
        assert!(
            err.to_string().contains("ambiguous reviewer verdict"),
            "{err}"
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
        // A verdict must still be one of the accepted values; unknown verdicts
        // and findings missing required fields stay refused.
        for raw in [
            r#"{"verdict": "MAYBE"}"#,
            r#"{"verdict": "NEEDS_FIX", "findings": [{"file": "", "severity": "high", "invariant": "x"}]}"#,
            r#"{"verdict": "NEEDS_FIX", "findings": [{"file": "a", "severity": "", "invariant": "x"}]}"#,
            r#"{"verdict": "NEEDS_FIX", "findings": [{"file": "a", "severity": "high", "invariant": ""}]}"#,
        ] {
            let err = evaluate_artifact(raw, Some("reviewer_verdict"), true).unwrap_err();
            assert_eq!(
                err.refusal_reason(),
                Some(RefusalReason::MalformedBarricadeArtifact)
            );
        }
    }

    #[test]
    fn a_valid_verdict_never_hides_a_co_occurring_invalid_candidate() {
        // Regression: a malformed candidate used to be skipped whenever a
        // `{"verdict":"PASS"}` appeared beside it. Any object carrying a
        // `verdict` key that fails validation must poison the whole artifact.
        for raw in [
            r#"{"verdict":"PASS"} {"verdict":"NEEDS_FIX","findings":[{"file":"","severity":"high","invariant":"x"}]}"#,
            r#"{"verdict":"PASS"} {"verdict":"MAYBE"}"#,
            r#"{"verdict":"PASS"} {"verdict":123}"#,
            r#"{"verdict":"PASS"} {"verdict":"NEEDS_FIX","findings":"not-an-array"}"#,
        ] {
            let err = match evaluate_artifact(raw, Some("reviewer_verdict"), true) {
                Ok(_) => panic!("accepted malformed co-occurring verdict: {raw}"),
                Err(error) => error,
            };
            assert_eq!(
                err.refusal_reason(),
                Some(RefusalReason::MalformedBarricadeArtifact),
                "{raw}"
            );
        }
    }

    #[test]
    fn nested_verdict_objects_poison_the_artifact() {
        // Regression: only the top-level object used to be inspected, so a
        // verdict hidden under `evidence` (or any nested object/array) was
        // skipped and a sibling PASS was accepted.
        for raw in [
            r#"{"evidence":{"verdict":"MAYBE"}} {"verdict":"PASS"}"#,
            r#"{"evidence":{"verdict":123}}"#,
            r#"{"evidence":{"verdict":"NEEDS_FIX","findings":[{"file":"","severity":"high","invariant":"x"}]}}"#,
            r#"{"evidence":[{"verdict":"MAYBE"}]}"#,
            r#"{"evidence":{"verdict":"PASS"}} {"verdict":"PASS"}"#,
        ] {
            let err = match evaluate_artifact(raw, Some("reviewer_verdict"), true) {
                Ok(_) => panic!("accepted a nested verdict: {raw}"),
                Err(error) => error,
            };
            assert_eq!(
                err.refusal_reason(),
                Some(RefusalReason::MalformedBarricadeArtifact),
                "{raw}: {err}"
            );
        }
    }

    #[test]
    fn malformed_verdict_json_poisons_the_artifact() {
        // Regression: a verdict-shaped fragment that fails to deserialize was
        // skipped, letting a valid PASS mask a trailing-comma or truncated
        // second verdict.
        for raw in [
            r#"{"verdict":"PASS"} {"verdict":"MAYBE",}"#,
            r#"{"verdict":"PASS"} {"verdict":"MAYBE""#,
            r#"{"verdict":"PASS"} {  "verdict" : "MAYBE",}"#,
            r#"{"verdict":"PASS"} {
                "verdict": "MAYBE""#,
        ] {
            let err = match evaluate_artifact(raw, Some("reviewer_verdict"), true) {
                Ok(_) => panic!("accepted a malformed verdict fragment: {raw}"),
                Err(error) => error,
            };
            assert_eq!(
                err.refusal_reason(),
                Some(RefusalReason::MalformedBarricadeArtifact),
                "{raw}: {err}"
            );
        }
    }

    #[test]
    fn prose_with_braces_beside_one_verdict_is_still_extracted() {
        // A `{` in prose (for example a Rust block) is not verdict-shaped and
        // must not poison the single real verdict.
        for raw in [
            "Here is the change:\n{ let x = 1; }\n{\"verdict\":\"PASS\"}",
            "Wrap it like `if x { y(); }` then {\"verdict\":\"PASS\"}",
            "Note { not json at all } and {\"verdict\":\"PASS\"}",
        ] {
            let outcome = evaluate_artifact(raw, Some("reviewer_verdict"), true)
                .unwrap_or_else(|error| panic!("rejected prose with braces: {raw:?}: {error}"));
            assert_eq!(outcome.decision, BarricadeDecision::StructuredOnly);
            assert!(outcome.schema_valid);
            assert!(!outcome.has_raw_prose);
            assert_eq!(
                outcome.value,
                Some(serde_json::json!({"verdict": "PASS", "findings": []})),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_pass_without_findings_normalizes_to_an_empty_findings_array() {
        let outcome = evaluate_artifact(r#"{"verdict":"pass"}"#, Some("reviewer_verdict"), true)
            .expect("PASS may omit findings");
        let value = outcome.value.expect("canonical value");
        assert_eq!(
            value,
            serde_json::json!({"verdict": "PASS", "findings": []})
        );
    }

    #[test]
    fn finding_defaults_fill_optional_fields_and_parse_numeric_lines() {
        let raw = r#"{
            "verdict": "needs_fix",
            "findings": [
                {"file": "src/lib.rs", "line": "42", "severity": "high", "invariant": "bounded"},
                {"file": "src/main.rs", "severity": "LOW", "invariant": "no panic", "repro": "cargo test"}
            ]
        }"#;
        let outcome =
            evaluate_artifact(raw, Some("reviewer_verdict"), true).expect("normalized verdict");
        let verdict: ReviewerVerdict =
            serde_json::from_value(outcome.value.expect("canonical value")).unwrap();
        assert_eq!(verdict.verdict, "NEEDS_FIX");
        assert_eq!(verdict.findings[0].line, 42);
        assert_eq!(verdict.findings[0].repro, "");
        assert_eq!(verdict.findings[1].line, 0);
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
    fn prose_around_one_verdict_is_transport_decoration() {
        for raw in [
            format!("Here is my verdict:\n```json\n{GOOD_VERDICT}\n```"),
            format!("```json\n{GOOD_VERDICT}\n```\nThanks!"),
            format!("```rust\n{GOOD_VERDICT}\n```"),
            format!("```json\n{GOOD_VERDICT}\n```\n```json\n{GOOD_VERDICT}\n```"),
            format!("```json\n{GOOD_VERDICT}"),
        ] {
            let outcome = evaluate_artifact(&raw, Some("reviewer_verdict"), true)
                .unwrap_or_else(|error| panic!("rejected one verdict: {raw:?}: {error}"));
            assert_eq!(outcome.decision, BarricadeDecision::StructuredOnly);
            assert!(outcome.schema_valid);
            assert!(!outcome.has_raw_prose);
        }
    }

    #[test]
    fn prose_with_no_verdict_object_is_still_refused() {
        for raw in [
            "Looks good to me.",
            "Here is my verdict:\nPASS\nThanks!",
            "```json\n{\"findings\": []}\n```",
        ] {
            let err = match evaluate_artifact(raw, Some("reviewer_verdict"), true) {
                Err(error) => error,
                Ok(_) => panic!("accepted prose with no verdict: {raw:?}"),
            };
            assert_eq!(
                err.refusal_reason(),
                Some(RefusalReason::MalformedBarricadeArtifact)
            );
        }
    }

    #[test]
    fn extract_reviewer_verdict_is_deterministic_and_dedupes_identical_values() {
        let raw = format!("```json\n{GOOD_VERDICT}\n```\nAgain: {GOOD_VERDICT}");
        let verdict = extract_reviewer_verdict(&raw)
            .unwrap()
            .expect("one distinct verdict");
        assert_eq!(verdict.verdict, "NEEDS_FIX");

        assert_eq!(extract_reviewer_verdict("no json here").unwrap(), None);
    }

    #[test]
    fn disabled_barricade_passes_prose_through() {
        let outcome = evaluate_artifact("plain prose", None, false).unwrap();
        assert_eq!(outcome.decision, BarricadeDecision::PassThrough);
        assert!(outcome.has_raw_prose);
    }

    #[test]
    fn reviewer_verdict_schema_is_strict_and_matches_struct_contract() {
        let schema = reviewer_verdict_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            schema["required"],
            serde_json::json!(["verdict", "findings"])
        );
        assert_eq!(
            schema["properties"]["verdict"]["enum"],
            serde_json::json!(["PASS", "NEEDS_FIX"])
        );
        let item = &schema["properties"]["findings"]["items"];
        assert_eq!(item["type"], "object");
        assert_eq!(item["additionalProperties"], false);
        assert_eq!(
            item["required"],
            serde_json::json!(["file", "line", "severity", "invariant", "repro"])
        );
        for field in ["file", "severity", "invariant", "repro"] {
            assert_eq!(item["properties"][field]["type"], "string", "{field}");
        }
        assert_eq!(item["properties"]["line"]["type"], "integer");
        assert_eq!(item["properties"]["line"]["minimum"], 0);
    }

    #[test]
    fn ranked_finding_fields_priority_mapping_and_confidence_coercion() {
        let raw = serde_json::json!({
            "verdict": "NEEDS_FIX",
            "findings": [
                {
                    "file": "src/a.rs",
                    "line": 12,
                    "severity": "critical",
                    "invariant": "no panic",
                    "repro": "cargo test",
                    "priority": "p0",
                    "confidence": 0.92,
                    "suggestion": "return Result instead of unwrap"
                },
                {
                    "file": "src/b.rs",
                    "line": 4,
                    "severity": "high",
                    "invariant": "bounds check",
                    "repro": "pass empty slice",
                    "confidence": 85
                },
                {
                    "file": "src/c.rs",
                    "line": 9,
                    "severity": "low",
                    "invariant": "style",
                    "repro": "n/a"
                }
            ]
        })
        .to_string();
        let verdict = extract_reviewer_verdict(&raw).unwrap().unwrap();
        assert_eq!(verdict.findings.len(), 3);
        assert_eq!(verdict.findings[0].priority.as_deref(), Some("P0"));
        assert_eq!(verdict.findings[0].effective_priority(), "P0");
        assert_eq!(verdict.findings[0].priority_rank(), 0);
        assert_eq!(verdict.findings[0].confidence, Some(92));
        assert_eq!(
            verdict.findings[0].suggestion.as_deref(),
            Some("return Result instead of unwrap")
        );

        assert_eq!(verdict.findings[1].priority, None);
        assert_eq!(verdict.findings[1].effective_priority(), "P1");
        assert_eq!(verdict.findings[1].priority_rank(), 1);
        assert_eq!(verdict.findings[1].confidence, Some(85));

        assert_eq!(verdict.findings[2].effective_priority(), "P3");
        assert_eq!(verdict.findings[2].priority_rank(), 3);

        let schema = ranked_reviewer_verdict_schema();
        assert_eq!(
            schema["properties"]["findings"]["items"]["properties"]["priority"]["enum"],
            serde_json::json!(["P0", "P1", "P2", "P3"])
        );
    }
}
