use serde::{Deserialize, Serialize};

/// External-effect risk used by durable execution and retry decisions.
///
/// This is deliberately independent from feature visibility. A feature
/// decides whether an operation exists in a scope; the effect class decides
/// how an attempted operation may be retried or reconciled.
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

    pub const fn is_retry_safe(self) -> bool {
        !matches!(self, Self::NonIdempotentWrite)
    }

    pub const fn risk(self) -> u8 {
        match self {
            Self::Pure => 0,
            Self::ReadOnly => 1,
            Self::IdempotentWrite => 2,
            Self::NonIdempotentWrite => 3,
        }
    }
}
