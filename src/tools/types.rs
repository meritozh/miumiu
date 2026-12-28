//! Tool type system.
//!
//! A `Tool` is the unit of tool definition: name, description, input schema,
//! owning feature, effect metadata, and the handler that executes it.

use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use miumiu_core::EffectClass;

use crate::features::{FeatureScopeId, FeatureSnapshot};

pub use miumiu_core::tool::*;

/// Typed invocation context passed to `ToolSetSnapshot::execute`.
#[derive(Debug, Clone)]
pub struct ToolInvocationContext {
    pub(super) feature_scope: FeatureScopeId,
    pub(super) feature_digest: String,
    stop: CancellationToken,
    /// Only a successful scoped dispatch attaches this immutable topology.
    /// Nested actions inherit the same visible definitions and handlers.
    dispatch_snapshot: Option<crate::tools::registry::ToolSetSnapshot>,
}

impl ToolInvocationContext {
    pub fn new(feature_scope: FeatureScopeId, features: &FeatureSnapshot) -> Self {
        Self::for_call(feature_scope, features, CancellationToken::new())
    }

    pub fn global(features: &FeatureSnapshot) -> Self {
        Self::new(FeatureScopeId::GLOBAL, features)
    }

    pub(super) fn for_call(
        feature_scope: FeatureScopeId,
        features: &FeatureSnapshot,
        stop: CancellationToken,
    ) -> Self {
        Self {
            feature_scope,
            feature_digest: features.digest.clone(),
            stop,
            dispatch_snapshot: None,
        }
    }

    /// The outer dispatch's validated, immutable tool topology. Action
    /// wrappers use it for both nested definition lookup and execution.
    /// A newly constructed invocation has no dispatch snapshot.
    pub fn tool_snapshot(&self) -> Option<&crate::tools::registry::ToolSetSnapshot> {
        self.dispatch_snapshot.as_ref()
    }

    pub(super) fn with_tool_snapshot(
        mut self,
        snapshot: crate::tools::registry::ToolSetSnapshot,
    ) -> Self {
        self.dispatch_snapshot = Some(snapshot);
        self
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
}

/// A trusted handler may use this only before performing any effects. Ordinary
/// handler errors remain uncertain for writes; messages never determine outcome.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct NoToolEffect(#[source] anyhow::Error);

impl NoToolEffect {
    pub(crate) fn new(error: impl Into<anyhow::Error>) -> Self {
        Self(error.into())
    }
}

/// Async handler trait — the actual logic a tool executes.
#[async_trait::async_trait]
pub trait ToolHandler: Send + Sync {
    async fn execute(
        &self,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value>;
}

pub type Tool = miumiu_contracts::tool::Tool<Arc<dyn ToolHandler>>;

/// Result of a tool execution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub success: bool,
    pub output: serde_json::Value,
    pub outcome: ToolOutcome,
    pub error: Option<String>,
}

impl ToolResult {
    pub(crate) fn rejected(error: impl Into<String>) -> Self {
        Self {
            success: false,
            output: serde_json::Value::Null,
            outcome: ToolOutcome::RejectedBeforeDispatch,
            error: Some(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_contracts_enforce_invariants() {
        let effect = ToolEffectContract::default();
        assert_eq!(effect.effect_class, EffectClass::NonIdempotentWrite);
        assert_eq!(
            ToolOutcome::dispatched_failure(effect),
            ToolOutcome::EffectUnknown
        );
        let idemp = ToolEffectContract::idempotent_write();
        assert_eq!(
            serde_json::to_value(idemp).unwrap()["effectClass"],
            "idempotentWrite"
        );
        assert_eq!(
            ToolOutcome::dispatched_failure(ToolEffectContract::read_only()),
            ToolOutcome::FailedNoEffect
        );
        assert_eq!(
            ToolOutcome::dispatched_failure(ToolEffectContract::idempotent_write()),
            ToolOutcome::EffectUnknown
        );
    }
}
