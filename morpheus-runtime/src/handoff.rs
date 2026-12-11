//! Mid-thread agent hotswap packets.
//!
//! A swap passes a compact, role-typed packet — verbatim intent, handles to
//! external memory and artifacts, and the latest Mark state — instead of a
//! flattened transcript. Serialization is deterministic and integrity-checked.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use morpheus_core::MarkState;
use serde::{Deserialize, Serialize};

/// Character budget for the verbatim turns that travel on the wire with a
/// handoff. Turns older than the budget are not dropped: they fold into the
/// reference document behind `packet_receipt`, which `read_handle` can reach.
pub const HANDOFF_WIRE_MAX_CHARS: usize = 24_000;
/// Hard cap on the number of wire turns, so a long tail of tiny messages does
/// not bloat every receiving prompt.
pub const HANDOFF_WIRE_MAX_MESSAGES: usize = 40;
/// Per-message character cap. Long messages keep their head and tail.
pub const HANDOFF_MAX_MESSAGE_CHARS: usize = 8_000;

/// One verbatim conversation turn carried across a resume or harness switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffMessage {
    pub role: String,
    pub text: String,
}

impl HandoffMessage {
    pub fn new(role: impl Into<String>, text: impl Into<String>) -> Self {
        let text = text.into();
        let text = text.trim().to_string();
        Self {
            role: role.into().trim().to_ascii_lowercase(),
            text: clamp_handoff_text(text, HANDOFF_MAX_MESSAGE_CHARS),
        }
    }
}

/// Keep the head and tail of an oversized message so both the original request
/// and the latest instruction survive.
fn clamp_handoff_text(text: String, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text;
    }
    let marker = "\n…\n";
    let marker_len = marker.chars().count();
    if max_chars <= marker_len + 4 {
        return text.chars().take(max_chars).collect();
    }
    let budget = max_chars - marker_len;
    let head_len = budget / 3;
    let tail_len = budget - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(char_count - tail_len).collect();
    format!("{}{marker}{}", head.trim_end(), tail.trim_start())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffPacket {
    pub verbatim_user_intent_and_rules: String,
    pub memory_and_artifact_handles: Vec<String>,
    pub latest_mark_state: String,
    /// The trailing conversation turns, verbatim, so the receiving agent can
    /// continue immediately instead of reconstructing intent from a summary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_messages: Vec<HandoffMessage>,
    /// Turns older than the wire budget, verbatim, kept only in the reference
    /// document. They are never sent as prompt text, but they survive behind
    /// `packet_receipt` so nothing from the conversation is silently lost.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_messages: Vec<HandoffMessage>,
    /// Receipt handle for the persisted reference document, when the engine
    /// stored it. This is a real `read_handle` target, unlike the packet hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet_receipt: Option<String>,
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
            recent_messages: Vec::new(),
            earlier_messages: Vec::new(),
            packet_receipt: None,
            source_harness: source_harness.into(),
            target_harness: target_harness.into(),
            created_at_unix_ms: crate::now_unix_ms(),
            packet_sha256: String::new(),
        };
        packet.seal();
        packet
    }

    /// Attach the conversation (oldest first) and reseal the packet. The
    /// newest turns that fit [`HANDOFF_WIRE_MAX_CHARS`] travel on the wire;
    /// everything older folds into the reference document.
    pub fn with_conversation(mut self, messages: impl IntoIterator<Item = HandoffMessage>) -> Self {
        self.set_conversation(messages);
        self
    }

    /// Split the conversation into the wire window and the reference-only
    /// tail, then reseal so the hash covers both.
    pub fn set_conversation(&mut self, messages: impl IntoIterator<Item = HandoffMessage>) {
        let all: Vec<HandoffMessage> = messages
            .into_iter()
            .filter(|message| !message.text.trim().is_empty())
            .collect();
        let mut start = all.len();
        let mut chars = 0usize;
        while start > 0 && all.len() - start < HANDOFF_WIRE_MAX_MESSAGES {
            let next = all[start - 1].text.chars().count();
            if start < all.len() && chars.saturating_add(next) > HANDOFF_WIRE_MAX_CHARS {
                break;
            }
            chars = chars.saturating_add(next);
            start -= 1;
        }
        // Always carry the newest turn, even if it alone exceeds the budget.
        if start == all.len() && !all.is_empty() {
            start = all.len() - 1;
        }
        self.earlier_messages = all[..start].to_vec();
        self.recent_messages = all[start..].to_vec();
        self.seal();
    }

    /// Record the receipt handle for the persisted reference document and
    /// reseal the packet over it.
    pub fn set_packet_receipt(&mut self, handle: impl Into<String>) {
        self.packet_receipt = Some(handle.into());
        self.seal();
    }

    /// The plain-text document persisted as `packet_receipt`: everything the
    /// receiving agent may want to retrieve later, without any self-referential
    /// hash claims.
    pub fn render_reference_document(&self) -> String {
        let mut out = format!(
            "[MORPHEUS HANDOFF REFERENCE · {} -> {} · mark {}]\n",
            self.source_harness, self.target_harness, self.latest_mark_state
        );
        if !self.earlier_messages.is_empty() {
            out.push_str(
                "Earlier conversation turns (verbatim, folded to keep the wire block bounded):\n",
            );
            for message in &self.earlier_messages {
                out.push_str(&format!(
                    "\n{}:\n{}\n",
                    message.role.to_ascii_uppercase(),
                    message.text.trim_end()
                ));
            }
        }
        if !self.recent_messages.is_empty() {
            out.push_str("Trailing conversation turns carried on the wire (oldest first):\n");
            for message in &self.recent_messages {
                out.push_str(&format!(
                    "\n{}:\n{}\n",
                    message.role.to_ascii_uppercase(),
                    message.text.trim_end()
                ));
            }
        }
        if !self.verbatim_user_intent_and_rules.trim().is_empty() {
            out.push_str("\nEarlier verbatim user intent and rules:\n");
            out.push_str(self.verbatim_user_intent_and_rules.trim_end());
            out.push('\n');
        }
        if self.memory_and_artifact_handles.is_empty() {
            out.push_str("\nHandles: none\n");
        } else {
            out.push_str("\nHandles:\n");
            for handle in &self.memory_and_artifact_handles {
                out.push_str(&format!("- {handle}\n"));
            }
        }
        out
    }

    /// The exact block Morpheus prepends to the receiving agent's next prompt:
    /// the trailing turns verbatim, plus references to the compacted handoff
    /// for anything older.
    pub fn render_prompt_block(&self, source_path: Option<&str>) -> String {
        let mut out = format!(
            "[MORPHEUS HANDOFF · {} -> {} · packet sha256:{} · mark {}",
            self.source_harness, self.target_harness, self.packet_sha256, self.latest_mark_state
        );
        if let Some(path) = source_path.map(str::trim).filter(|path| !path.is_empty()) {
            out.push_str(&format!(" · source {path}"));
        }
        out.push_str("]\n");

        if self.recent_messages.is_empty() {
            out.push_str(
                "The trailing turns were unavailable; continue from the compacted handoff below.\n",
            );
        } else {
            out.push_str(&format!(
                "You are taking over mid-task. The last {} messages are reproduced verbatim, oldest first:\n",
                self.recent_messages.len()
            ));
            for message in &self.recent_messages {
                out.push_str(&format!(
                    "\n{}:\n{}\n",
                    message.role.to_ascii_uppercase(),
                    message.text.trim_end()
                ));
            }
        }

        if self.earlier_messages.is_empty() {
            out.push_str("\nThe full compacted handoff remains available by reference if you need anything older:\n");
        } else {
            out.push_str(&format!(
                "\n{} earlier turns and the full compacted handoff remain available by reference if you need anything older:\n",
                self.earlier_messages.len()
            ));
        }
        match self.packet_receipt.as_deref() {
            Some(handle) => {
                out.push_str(&format!(
                    "- packet reference: {handle} (retrieve with read_handle)\n"
                ));
            }
            None => {
                out.push_str(&format!(
                    "- packet sha256:{} (integrity id; the reference document was not persisted)\n",
                    self.packet_sha256
                ));
            }
        }
        out.push_str(&format!("- latest mark: {}\n", self.latest_mark_state));
        if self.memory_and_artifact_handles.is_empty() {
            out.push_str("- handles: none\n");
        } else {
            out.push_str("- handles (retrieve with read_handle):\n");
            for handle in &self.memory_and_artifact_handles {
                out.push_str(&format!("  - {handle}\n"));
            }
        }
        let intent = self.verbatim_user_intent_and_rules.trim();
        let remaining: Vec<&str> = intent
            .split("\n\n")
            .map(str::trim)
            .filter(|paragraph| !paragraph.is_empty())
            .filter(|paragraph| {
                !self
                    .recent_messages
                    .iter()
                    .chain(self.earlier_messages.iter())
                    .any(|message| message.text.contains(*paragraph))
            })
            .collect();
        if !remaining.is_empty() {
            out.push_str("\nEarlier verbatim user intent and rules captured in the packet:\n");
            out.push_str(&remaining.join("\n\n"));
            out.push('\n');
        }
        out.push_str("---\n");
        out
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
    fn conversation_is_rendered_and_covered_by_the_seal() {
        let packet = HandoffPacket::new(
            "Implement the phase and never edit morpheus-core.",
            vec!["sha256:ab".into()],
            MarkState::Pending,
            "pi",
            "claude",
        )
        .with_conversation((1..=7).map(|i| {
            let role = if i % 2 == 0 { "assistant" } else { "user" };
            HandoffMessage::new(role, format!("message {i}"))
        }));

        assert_eq!(
            packet.recent_messages.len(),
            7,
            "small turns all fit the wire budget"
        );
        assert!(packet.earlier_messages.is_empty());
        assert_eq!(packet.recent_messages[0].text, "message 1");
        assert_eq!(packet.recent_messages[0].role, "user");
        assert_eq!(packet.recent_messages[1].role, "assistant");
        packet
            .verify()
            .expect("conversation turns are covered by the seal");

        let block = packet.render_prompt_block(Some("/tmp/session.jsonl"));
        assert!(block.contains("source /tmp/session.jsonl"));
        assert!(block.contains("The last 7 messages are reproduced verbatim"));
        assert!(block.contains("ASSISTANT:\nmessage 2"));
        assert!(block.contains(&format!("packet sha256:{}", packet.packet_sha256)));
        assert!(block.contains("read_handle"));
        assert!(block.contains("Earlier verbatim user intent and rules"));

        // A persisted reference is advertised by its real receipt handle.
        let mut packet = packet;
        packet.set_packet_receipt("sha256:feed");
        packet
            .verify()
            .expect("receipt handle is covered by the seal");
        let block = packet.render_prompt_block(None);
        assert!(block.contains("packet reference: sha256:feed (retrieve with read_handle)"));
        assert!(!block.contains("the reference document was not persisted"));

        let long = HandoffMessage::new("user", "x".repeat(HANDOFF_MAX_MESSAGE_CHARS + 256));
        assert!(long.text.chars().count() <= HANDOFF_MAX_MESSAGE_CHARS);
        assert!(long.text.contains('…'));
    }

    #[test]
    fn older_turns_fold_into_the_reference_without_bloating_the_wire() {
        let packet =
            HandoffPacket::new("intent", Vec::new(), MarkState::Pending, "pi", "claude")
                .with_conversation((0..5).map(|i| {
                    HandoffMessage::new("user", format!("turn {i} {}", "x".repeat(7_000)))
                }));

        let wire_chars: usize = packet
            .recent_messages
            .iter()
            .map(|message| message.text.chars().count())
            .sum();
        assert!(
            wire_chars <= HANDOFF_WIRE_MAX_CHARS,
            "the wire block must stay inside the budget"
        );
        assert_eq!(
            packet.recent_messages.len() + packet.earlier_messages.len(),
            5,
            "no turn is dropped"
        );
        assert!(
            !packet.earlier_messages.is_empty(),
            "older turns must be folded into the reference"
        );
        assert_eq!(
            packet.recent_messages.last().unwrap().text,
            format!("turn 4 {}", "x".repeat(7_000))
        );

        let block = packet.render_prompt_block(None);
        assert!(!block.contains("turn 0"), "older turns stay off the wire");
        assert!(block.contains("earlier turns and the full compacted handoff"));

        let document = packet.render_reference_document();
        assert!(
            document.contains("turn 0"),
            "older turns survive in the receipt"
        );
        assert!(document.contains("Earlier conversation turns"));
        packet.verify().unwrap();

        // The seal covers folded turns too.
        let mut tampered = packet.clone();
        tampered.earlier_messages[0].text.push('!');
        assert!(tampered.verify().is_err());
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
