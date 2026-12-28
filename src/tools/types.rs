//! Tool type system.
//!
//! A `Tool` is the unit of tool definition: name, description, input schema,
//! owning feature, effect metadata, and the handler that executes it.

use std::sync::Arc;

#[cfg(test)]
use miumiu_core::EffectClass;

use crate::features::{FeatureScopeId, FeatureSnapshot};

pub use miumiu_core::tool::*;

/// Typed invocation context passed to `ToolSetSnapshot::execute`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationContext {
    #[serde(skip)]
    pub(crate) attempt_abort: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[serde(skip)]
    pub feature_scope: FeatureScopeId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    /// Only a successful scoped dispatch attaches this immutable topology.
    /// Nested actions inherit the same visible definitions and handlers.
    #[serde(skip)]
    dispatch_snapshot: Option<crate::tools::registry::ToolSetSnapshot>,
}

impl ToolInvocationContext {
    pub fn new(feature_scope: FeatureScopeId, features: &FeatureSnapshot) -> Self {
        Self::from_snapshot(feature_scope, &features.digest)
    }

    pub fn global(features: &FeatureSnapshot) -> Self {
        Self::new(FeatureScopeId::GLOBAL, features)
    }

    pub(crate) fn from_snapshot(scope: FeatureScopeId, feature_digest: &str) -> Self {
        Self {
            feature_scope: scope,
            attempt_abort: None,
            feature_digest: Some(feature_digest.to_string()),
            invocation_id: None,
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

    pub fn with_invocation_id(mut self, id: impl Into<String>) -> Self {
        self.invocation_id = Some(id.into());
        self
    }

    pub(crate) fn stopped(&self) -> bool {
        self.attempt_abort
            .as_ref()
            .is_some_and(|v| v.load(std::sync::atomic::Ordering::SeqCst))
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
    fn prepare_approval(
        &self,
        _input: &serde_json::Value,
    ) -> anyhow::Result<Option<miumiu_contracts::tool::PreparedEffect<Arc<dyn ToolHandler>>>> {
        Ok(None)
    }
    /// Arguments that identify an external effect. Implementations normalize
    /// the same defaults as execution and omit execution-only controls.
    fn effect_input(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        Ok(input.clone())
    }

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
