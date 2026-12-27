use serde::{Deserialize, Serialize};

/// What a tool can change, independent of which features make it visible.
/// Dispatch uses this to decide when an effect needs approval and when
/// a failure leaves the outcome uncertain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EffectClass {
    #[default]
    Pure,
    ReadOnly,
    IdempotentWrite,
    NonIdempotentWrite,
}

impl EffectClass {
    pub const fn is_write(self) -> bool {
        matches!(self, Self::IdempotentWrite | Self::NonIdempotentWrite)
    }
}
