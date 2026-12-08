//! Deterministic Mark issuer.
//!
//! Nothing here emits a Mark on its own: every verifier produces a
//! `VerifierOutcome` and the state transition is decided by the verified
//! `DefaultMarkPolicy::evaluate_mark`.

use crate::error::{Result, RuntimeError};
use crate::hash::{parse_handle, sha256_file, sha256_hex};
use morpheus_core::{DefaultMarkPolicy, MarkPolicy, MarkState, VerifierOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

/// A recorded mark. Only a deterministic, passing check can produce one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub task_id: String,
    pub claim: String,
    pub verifier: String,
    pub verifier_params: Value,
    pub artifact_ref: String,
    pub artifact_sha256: String,
    pub passed_at_unix_ms: u64,
}

impl Mark {
    pub fn mark_state_str(&self) -> &'static str {
        "Marked"
    }

    pub fn integrity_sha256(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(sha256_hex(&bytes))
    }
}

/// The deterministic verdict of one verification attempt.
#[derive(Debug, Clone)]
pub struct VerificationReport {
    pub state: MarkState,
    pub outcome: VerifierOutcome,
    pub verifier: String,
    pub verifier_params: Value,
    pub artifact_ref: String,
    pub artifact_sha256: String,
    pub detail: String,
}

impl VerificationReport {
    pub fn passed(&self) -> bool {
        self.state == MarkState::Marked
    }

    /// Build a Mark only when the verified policy says the attempt is Marked.
    pub fn mark_if_passed(
        &self,
        task_id: impl Into<String>,
        claim: impl Into<String>,
    ) -> Option<Mark> {
        if self.state != MarkState::Marked {
            return None;
        }
        Some(Mark {
            task_id: task_id.into(),
            claim: claim.into(),
            verifier: self.verifier.clone(),
            verifier_params: self.verifier_params.clone(),
            artifact_ref: self.artifact_ref.clone(),
            artifact_sha256: self.artifact_sha256.clone(),
            passed_at_unix_ms: crate::now_unix_ms(),
        })
    }
}

fn evaluate_fresh(outcome: VerifierOutcome) -> MarkState {
    // Every verifier attempt begins Pending; only MarkPolicy decides the next
    // state. A failed verdict can never become a Mark.
    DefaultMarkPolicy::evaluate_mark(MarkState::Pending, outcome)
}

fn outcome_for(passed: bool, artifact_hash_present: bool) -> VerifierOutcome {
    VerifierOutcome {
        deterministic: true,
        passed,
        artifact_hash_present,
        verifier_id_present: true,
    }
}

/// Verify a pure-Verus crate in-process with `edelweiss::verify_with_lockfile`.
pub fn verify_edelweiss(
    crate_dir: impl AsRef<Path>,
    lockfile: impl AsRef<Path>,
) -> Result<VerificationReport> {
    let crate_dir = crate_dir.as_ref();
    let lockfile = lockfile.as_ref();

    let report = edelweiss::verify_with_lockfile(crate_dir, lockfile, None)
        .map_err(RuntimeError::Verification)?;

    let (passed, artifact_sha256) = match &report.verdict {
        edelweiss::Verdict::Verified(manifest) => (true, manifest.impl_sha256.clone()),
        edelweiss::Verdict::Rejected(_) => (false, String::new()),
    };
    let artifact_hash_present = !artifact_sha256.is_empty();
    let outcome = outcome_for(passed, artifact_hash_present);
    let state = evaluate_fresh(outcome);
    let detail = report.to_json_value().to_string();

    Ok(VerificationReport {
        state,
        outcome,
        verifier: "edelweiss".into(),
        verifier_params: json!({
            "crate_dir": crate_dir.display().to_string(),
            "lockfile": lockfile.display().to_string(),
            "verifier_exit_code": report.verifier_exit_code,
            "diagnostics": report.verifier_diagnostics.trim(),
        }),
        artifact_ref: crate_dir.display().to_string(),
        artifact_sha256,
        detail,
    })
}

/// Run a deterministic command; success is the exit status. The artifact hash
/// is read from `artifact_path` (if it exists) and must be present for a mark.
pub fn verify_command<S: AsRef<str>>(
    cmd: &str,
    args: &[S],
    cwd: impl AsRef<Path>,
    artifact_path: impl AsRef<Path>,
) -> Result<VerificationReport> {
    let cwd = cwd.as_ref();
    let artifact_path = artifact_path.as_ref();

    let output = Command::new(cmd)
        .args(args.iter().map(|a| a.as_ref()))
        .current_dir(cwd)
        .output()
        .map_err(|e| RuntimeError::Verification(format!("spawn {cmd}: {e}")))?;

    let (artifact_sha256, artifact_hash_present) = match sha256_file(artifact_path) {
        Ok(hash) => (hash, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(e) => {
            return Err(RuntimeError::Verification(format!(
                "hash {}: {e}",
                artifact_path.display()
            )))
        }
    };

    let passed = output.status.success();
    let outcome = outcome_for(passed, artifact_hash_present);
    let state = evaluate_fresh(outcome);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = format!(
        "exit={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        stdout.trim(),
        stderr.trim()
    );

    Ok(VerificationReport {
        state,
        outcome,
        verifier: "command".into(),
        verifier_params: json!({
            "command": cmd,
            "args": args.iter().map(|a| a.as_ref()).collect::<Vec<_>>(),
            "cwd": cwd.display().to_string(),
            "exit_code": output.status.code(),
        }),
        artifact_ref: artifact_path.display().to_string(),
        artifact_sha256,
        detail,
    })
}

/// Compare an artifact's SHA-256 against an expected value.
pub fn verify_file_hash(
    artifact_path: impl AsRef<Path>,
    expected_sha256: &str,
) -> Result<VerificationReport> {
    let artifact_path = artifact_path.as_ref();
    let expected = parse_handle(expected_sha256)
        .map(|hex| hex.to_ascii_lowercase())
        .unwrap_or_else(|| expected_sha256.trim().to_ascii_lowercase());

    let (artifact_sha256, artifact_hash_present) = match std::fs::read(artifact_path) {
        Ok(bytes) => (sha256_hex(&bytes), true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(e) => {
            return Err(RuntimeError::Verification(format!(
                "read {}: {e}",
                artifact_path.display()
            )))
        }
    };

    let passed = artifact_hash_present && artifact_sha256 == expected;
    let outcome = outcome_for(passed, artifact_hash_present);
    let state = evaluate_fresh(outcome);

    Ok(VerificationReport {
        state,
        outcome,
        verifier: "file_sha256".into(),
        verifier_params: json!({
            "path": artifact_path.display().to_string(),
            "expected_sha256": expected,
        }),
        artifact_ref: artifact_path.display().to_string(),
        artifact_sha256,
        detail: if passed {
            "artifact hash matches".into()
        } else {
            "artifact hash does not match".into()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_hash_marks_only_on_match() {
        let dir = crate::test_support::temp_dir("mark-file-hash");
        let artifact = dir.join("artifact.txt");
        std::fs::write(&artifact, b"done").unwrap();
        let expected = sha256_hex(b"done");

        let good = verify_file_hash(&artifact, &expected).unwrap();
        assert!(good.passed());
        assert_eq!(good.state, MarkState::Marked);
        assert!(good.mark_if_passed("task_1", "artifact matches").is_some());

        let bad = verify_file_hash(&artifact, &"0".repeat(64)).unwrap();
        assert!(!bad.passed());
        assert_eq!(bad.state, MarkState::VerificationFailed);
        assert!(bad.mark_if_passed("task_1", "artifact matches").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_verifier_gates_through_policy() {
        let dir = crate::test_support::temp_dir("mark-command");
        let artifact = dir.join("artifact.txt");
        std::fs::write(&artifact, b"artifact").unwrap();

        let ok = verify_command("true", &[] as &[&str], &dir, &artifact).unwrap();
        assert!(ok.passed());

        let failed = verify_command("false", &[] as &[&str], &dir, &artifact).unwrap();
        assert!(!failed.passed());
        assert_eq!(failed.state, MarkState::VerificationFailed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_artifact_cannot_be_marked() {
        let dir = crate::test_support::temp_dir("mark-missing");
        let missing = dir.join("absent.bin");
        let report = verify_file_hash(&missing, &"0".repeat(64)).unwrap();
        assert!(!report.outcome.artifact_hash_present);
        assert_eq!(report.state, MarkState::VerificationFailed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// In-process Edelweiss verification of the frozen core. This test is the
    /// end-to-end proof that the runtime consumes the same lockfile that
    /// `edw verify` uses.
    #[test]
    fn edelweiss_verifies_morpheus_core_in_process() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let core = workspace.join("morpheus-core");
        let lock = core.join("spec.edw.lock.json");
        let report = verify_edelweiss(&core, &lock).unwrap();
        assert!(
            report.passed(),
            "morpheus-core failed in-process verification: {}\n{}",
            report.detail,
            report.verifier_params
        );
        let mark = report
            .mark_if_passed("phase2a", "morpheus-core verifies against its lockfile")
            .unwrap();
        assert_eq!(mark.verifier, "edelweiss");
        assert_eq!(mark.artifact_sha256.len(), 64);
    }
}
