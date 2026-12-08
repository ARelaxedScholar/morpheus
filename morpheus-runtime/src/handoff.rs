//! Mid-thread agent hotswap packets.
//!
//! A swap passes a compact, role-typed packet — verbatim intent, handles to
//! external memory and artifacts, and the latest Mark state — instead of a
//! flattened transcript. Serialization is deterministic and integrity-checked.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use morpheus_core::MarkState;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffPacket {
    pub verbatim_user_intent_and_rules: String,
    pub memory_and_artifact_handles: Vec<String>,
    pub latest_mark_state: String,
    pub source_harness: String,
    pub target_harness: String,
    pub created_at_unix_ms: u64,
    pub packet_sha256: String,
}

/// Ledger-safe string form of a Mark state.
pub fn mark_state_str(state: MarkState) -> &'static str {
    match state {
        MarkState::Pending => "Pending",
        MarkState::VerificationFailed => "VerificationFailed",
        MarkState::Marked => "Marked",
    }
}

impl HandoffPacket {
    pub fn new(
        verbatim_user_intent_and_rules: impl Into<String>,
        memory_and_artifact_handles: Vec<String>,
        latest_mark_state: MarkState,
        source_harness: impl Into<String>,
        target_harness: impl Into<String>,
    ) -> Self {
        let mut packet = Self {
            verbatim_user_intent_and_rules: verbatim_user_intent_and_rules.into(),
            memory_and_artifact_handles,
            latest_mark_state: mark_state_str(latest_mark_state).into(),
            source_harness: source_harness.into(),
            target_harness: target_harness.into(),
            created_at_unix_ms: crate::now_unix_ms(),
            packet_sha256: String::new(),
        };
        packet.seal();
        packet
    }

    /// SHA-256 over the packet with `packet_sha256` blanked.
    pub fn compute_sha256(&self) -> Result<String> {
        let mut clone = self.clone();
        clone.packet_sha256.clear();
        let bytes = serde_json::to_vec(&clone)?;
        Ok(sha256_hex(&bytes))
    }

    pub fn seal(&mut self) {
        if let Ok(hash) = self.compute_sha256() {
            self.packet_sha256 = hash;
        }
    }

    /// Deterministic serialization of the sealed packet.
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn from_json(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    /// Verify integrity and structural completeness.
    pub fn verify(&self) -> Result<()> {
        if self.source_harness.is_empty() || self.target_harness.is_empty() {
            return Err(RuntimeError::Integrity(
                "handoff packet is missing a source or target harness".into(),
            ));
        }
        if self.verbatim_user_intent_and_rules.is_empty() {
            return Err(RuntimeError::Integrity(
                "handoff packet lost the verbatim user intent".into(),
            ));
        }
        let expected = self.compute_sha256()?;
        if expected != self.packet_sha256 {
            return Err(RuntimeError::Integrity(format!(
                "packet_sha256 mismatch: stored {}, computed {expected}",
                self.packet_sha256
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_round_trips_and_verifies() {
        let handles = vec![
            "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            "sha256:2222222222222222222222222222222222222222222222222222222222222222".to_string(),
        ];
        let packet = HandoffPacket::new(
            "Implement Phase 2A exactly as specified. Never edit morpheus-core.",
            handles.clone(),
            MarkState::Marked,
            "agy",
            "claude",
        );
        assert_eq!(packet.packet_sha256.len(), 64);
        packet.verify().unwrap();

        let text = packet.to_json().unwrap();
        let restored = HandoffPacket::from_json(&text).unwrap();
        assert_eq!(restored, packet);
        assert_eq!(restored.memory_and_artifact_handles, handles);
        assert_eq!(restored.latest_mark_state, "Marked");
        restored.verify().unwrap();
    }

    #[test]
    fn tampering_is_detected() {
        let mut packet = HandoffPacket::new(
            "original intent",
            Vec::new(),
            MarkState::Pending,
            "pi",
            "reasonix",
        );
        packet.verbatim_user_intent_and_rules = "quietly rewritten intent".into();
        let err = packet.verify().unwrap_err();
        assert!(matches!(err, RuntimeError::Integrity(_)));
    }
}
