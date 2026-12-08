//! Morpheus core: formally verified grant, sight, mark and barricade gates.
//!
//! The frozen contract surface lives in [`spec`]; the modules below provide the
//! concrete, Verus-verified implementations that satisfy it.

pub mod barricade;
pub mod grant;
pub mod mark;
pub mod sight;
pub mod spec;

pub use barricade::DefaultBarricadePolicy;
pub use grant::DefaultGrantPolicy;
pub use mark::DefaultMarkPolicy;
pub use sight::DefaultSightPolicy;

pub use spec::{
    AdapterCapabilities, AdapterTier, BarricadeDecision, BarricadePolicy, BudgetMeterMode, EdgMode,
    FreehandMode, Grant, GrantPolicy, MarkPolicy, MarkState, ModelTier, PolicyAxes, ReceiptsMode,
    RefusalReason, ShapedMetrics, SightDecision, SightPolicy, SightRequest, VerifierOutcome,
};
