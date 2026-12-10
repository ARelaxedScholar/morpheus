//! Runtime error surface.
//!
//! Policy refusals always carry the exact `morpheus_core::RefusalReason`; the
//! runtime never invents a reason of its own.

use morpheus_core::{MarkState, RefusalReason};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, RuntimeError>;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),

    /// A gate from `morpheus_core` refused the operation.
    #[error("refused ({reason:?}): {detail}")]
    Refused {
        reason: RefusalReason,
        detail: String,
    },

    #[error("unknown harness: {0}")]
    UnknownHarness(String),

    #[error("unknown profile: {0}")]
    UnknownProfile(String),

    #[error("invalid profile: {0}")]
    InvalidProfile(String),

    #[error("unknown {kind} name: {name}")]
    UnknownName { kind: &'static str, name: String },

    #[error("ledger error: {0}")]
    Ledger(String),

    #[error("ledger chain broken at seq {seq}: {detail}")]
    ChainBroken { seq: u64, detail: String },

    #[error("memory error: {0}")]
    Memory(String),

    #[error("promotion rejected: mark state {0:?} is not Marked")]
    PromotionRejected(MarkState),

    #[error("malformed barricade artifact: {0}")]
    MalformedBarricadeArtifact(String),

    #[error("adapter error: {0}")]
    Adapter(String),

    #[error("provider error: {0}")]
    Provider(String),

    #[error("tool error: {0}")]
    Tool(String),

    #[error("verification error: {0}")]
    Verification(String),

    #[error("mcp error: {0}")]
    Mcp(String),

    #[error("integrity check failed: {0}")]
    Integrity(String),

    #[error("cancelled")]
    Cancelled,
}

impl RuntimeError {
    pub fn refusal(reason: RefusalReason, detail: impl Into<String>) -> Self {
        Self::Refused {
            reason,
            detail: detail.into(),
        }
    }

    /// The typed refusal reason, when this error is a policy refusal.
    pub fn refusal_reason(&self) -> Option<RefusalReason> {
        match self {
            Self::Refused { reason, .. } => Some(*reason),
            _ => None,
        }
    }
}
