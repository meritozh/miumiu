//! Tool type system.
//!
//! A `Tool` is the unit of tool definition: name, description, input schema,
//! owning feature, effect metadata, and the handler that executes it.

use std::sync::Arc;

use miumiu_core::{FeatureId, FeatureScopeId, FeatureSnapshot, RunContext};

// Moved to miumiu-contracts (Phase 1 — break agent↔llm cycle).
pub use miumiu_contracts::tools::{
    MemoryExposureContract, ToolEffectContract, ToolOutcome, MAX_MEMORY_EXPOSURE_BYTES,
    MAX_MEMORY_EXPOSURE_FIELDS, MAX_MEMORY_EXPOSURE_POINTER_BYTES, MEMORY_EXPOSURE_SCHEMA_VERSION,
};

/// Typed invocation context passed to `ToolSetSnapshot::execute`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationContext {
    #[serde(skip)]
    pub feature_scope: FeatureScopeId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunContext>,
    /// Durable graph-execution metadata. This is absent for ordinary chat and
    /// legacy workflow calls, preserving their existing invocation contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<GraphToolInvocationContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    /// Only a successful scoped dispatch attaches this immutable topology.
    /// Nested actions inherit the same visible definitions and handlers.
    #[serde(skip)]
    dispatch_snapshot: Option<crate::registry::ToolSetSnapshot>,
}

impl ToolInvocationContext {
    pub fn new(feature_scope: FeatureScopeId, features: &FeatureSnapshot) -> Self {
        Self {
            feature_scope,
            feature_digest: Some(features.digest.clone()),
            run: None,
            graph: None,
            invocation_id: None,
            dispatch_snapshot: None,
        }
    }

    pub fn global(features: &FeatureSnapshot) -> Self {
        Self::new(FeatureScopeId::GLOBAL, features)
    }

    pub(crate) fn from_snapshot(scope: FeatureScopeId, feature_digest: &str) -> Self {
        Self {
            feature_scope: scope,
            feature_digest: Some(feature_digest.to_string()),
            run: None,
            graph: None,
            invocation_id: None,
            dispatch_snapshot: None,
        }
    }

    /// The outer dispatch's validated, immutable tool topology. Action
    /// wrappers use it for both nested definition lookup and execution.
    /// A newly constructed invocation has no dispatch snapshot.
    pub fn tool_snapshot(&self) -> Option<&crate::registry::ToolSetSnapshot> {
        self.dispatch_snapshot.as_ref()
    }

    pub(super) fn with_tool_snapshot(mut self, snapshot: crate::registry::ToolSetSnapshot) -> Self {
        self.dispatch_snapshot = Some(snapshot);
        self
    }

    pub fn with_run(mut self, run: RunContext) -> Self {
        self.run = Some(run);
        self
    }

    pub fn with_invocation_id(mut self, id: impl Into<String>) -> Self {
        self.invocation_id = Some(id.into());
        self
    }

    pub fn with_graph(mut self, graph: GraphToolInvocationContext) -> Self {
        self.graph = Some(graph);
        self
    }

    pub fn run_id(&self) -> Option<&str> {
        self.run.as_ref().map(|run| run.run_id.as_str())
    }

    pub fn graph_node_execution_id(&self) -> Option<&str> {
        self.graph
            .as_ref()
            .map(|graph| graph.node_execution_id.as_str())
    }

    pub fn idempotency_key(&self) -> Option<&str> {
        self.graph
            .as_ref()
            .map(|graph| graph.idempotency_key.as_str())
            .or(self.invocation_id.as_deref())
    }

    pub fn graph_attempt(&self) -> Option<u32> {
        self.graph.as_ref().map(|graph| graph.attempt)
    }
}

/// Stable execution identity supplied by the graph runtime to a tool.
///
/// The idempotency key remains stable across attempts of the same logical
/// node. `attempt` identifies the current durable node attempt and is intended
/// for observability, not for deriving a new effect identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphToolInvocationContext {
    pub node_execution_id: String,
    pub idempotency_key: String,
    pub attempt: u32,
}

impl GraphToolInvocationContext {
    pub fn new(
        node_execution_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        attempt: u32,
    ) -> Self {
        Self {
            node_execution_id: node_execution_id.into(),
            idempotency_key: idempotency_key.into(),
            attempt,
        }
    }
}

/// Async handler trait — the actual logic a tool executes.
#[async_trait::async_trait]
pub trait ToolHandler: Send + Sync {
    /// Arguments that identify an external effect. Implementations normalize
    /// the same defaults as execution and omit execution-only controls.
    fn effect_input(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        Ok(input.clone())
    }

    /// Trusted provenance for copied context content. Ordinary external
    /// observations have no dependency on previously stored context records.
    async fn execute_with_sources(
        &self,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        Ok(DerivedToolOutput {
            value: self.execute(input, context).await?,
            sources: Vec::new(),
        })
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value>;
}

/// A single tool: schema, owning feature, effect metadata, and handler.
///
/// Agent scopes determine which feature contributions are visible, so
/// execution has no separate permission lookup.
#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// JSON Schema for the successful handler value. Graph plans pin the
    /// combined input/output contract hash and validate this schema after
    /// dispatch.
    pub output_schema: serde_json::Value,
    pub feature: FeatureId,
    pub effect: ToolEffectContract,
    pub memory_exposure: MemoryExposureContract,
    pub handler: Arc<dyn ToolHandler>,
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("output_schema", &self.output_schema)
            .field("feature", &self.feature)
            .field("effect", &self.effect)
            .field("memory_exposure", &self.memory_exposure)
            .finish()
    }
}

/// Result of a tool execution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub context_sources: Vec<mmdb::context::RecordPin>,
    pub success: bool,
    pub output: serde_json::Value,
    pub outcome: ToolOutcome,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DerivedToolOutput {
    pub value: serde_json::Value,
    pub sources: Vec<mmdb::context::RecordPin>,
}

pub fn merge_context_sources(
    target: &mut Vec<mmdb::context::RecordPin>,
    sources: impl IntoIterator<Item = mmdb::context::RecordPin>,
) -> anyhow::Result<()> {
    for pin in sources {
        if !target.contains(&pin) {
            anyhow::ensure!(
                target.len() < mmdb::context::MAX_CONTEXT_SOURCES - 1,
                "derived content exceeds the source dependency budget"
            );
            target.push(pin);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_core::EffectClass;

    #[test]
    fn effect_contract_defaults_to_fail_safe_non_idempotent_write() {
        let effect = ToolEffectContract::default();
        assert_eq!(effect.effect_class, EffectClass::NonIdempotentWrite);
        assert!(!effect.is_automatic_retry_safe());
        assert!(!effect.supports_idempotency_key);
        assert!(!effect.supports_reconciliation);
        assert!(!effect.supports_compensation);
    }

    #[test]
    fn graph_context_exposes_stable_effect_identity() {
        let context =
            ToolInvocationContext::global(&miumiu_contracts::features::standard_snapshot())
                .with_graph(GraphToolInvocationContext::new(
                    "execution-1",
                    "effect-1",
                    2,
                ));

        assert_eq!(context.graph_node_execution_id(), Some("execution-1"));
        assert_eq!(context.idempotency_key(), Some("effect-1"));
        assert_eq!(context.graph_attempt(), Some(2));
    }

    #[test]
    fn effect_capabilities_are_explicit_and_serializable() {
        let effect = ToolEffectContract::idempotent_write()
            .with_idempotency_key_support()
            .with_reconciliation_support()
            .with_compensation_support();
        let encoded = serde_json::to_value(effect).unwrap();

        assert_eq!(encoded["effectClass"], "idempotentWrite");
        assert_eq!(encoded["supportsIdempotencyKey"], true);
        assert_eq!(encoded["supportsReconciliation"], true);
        assert_eq!(encoded["supportsCompensation"], true);
        assert!(effect.is_automatic_retry_safe());
    }

    #[test]
    fn graph_may_overdeclare_but_never_underdeclare_tool_effects() {
        assert!(ToolEffectContract::read_only()
            .accepts_graph_declaration(EffectClass::NonIdempotentWrite));
        assert!(ToolEffectContract::idempotent_write()
            .accepts_graph_declaration(EffectClass::IdempotentWrite));
        assert!(!ToolEffectContract::non_idempotent_write()
            .accepts_graph_declaration(EffectClass::ReadOnly));
        assert!(!ToolEffectContract::read_only().accepts_graph_declaration(EffectClass::Pure));
    }

    #[test]
    fn tool_outcomes_serialize_and_preserve_dispatch_uncertainty() {
        assert_eq!(
            serde_json::to_value(ToolOutcome::RejectedBeforeDispatch).unwrap(),
            "rejectedBeforeDispatch"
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

    #[test]
    fn memory_exposure_is_default_deny_and_rejects_ambiguous_pointers() {
        let none = MemoryExposureContract::default();
        assert!(none.argument_fields().is_empty());
        assert!(none.result_fields().is_empty());
        assert!(none.error_fields().is_empty());

        assert!(
            MemoryExposureContract::json_pointers(vec!["".into()], vec![], vec![], 128).is_err()
        );
        assert!(
            MemoryExposureContract::json_pointers(vec!["/a~2b".into()], vec![], vec![], 128)
                .is_err()
        );
        assert!(MemoryExposureContract::json_pointers(
            vec!["/same".into(), "/same".into()],
            vec![],
            vec![],
            128
        )
        .is_err());
        assert!(
            MemoryExposureContract::json_pointers(vec!["/safe".into()], vec![], vec![], 0).is_err()
        );
        assert!(MemoryExposureContract::json_pointers(
            vec!["/safe".into()],
            vec![],
            vec![],
            MAX_MEMORY_EXPOSURE_BYTES + 1
        )
        .is_err());
        assert!(MemoryExposureContract::json_pointers(
            vec![format!(
                "/{}",
                "x".repeat(MAX_MEMORY_EXPOSURE_POINTER_BYTES)
            )],
            vec![],
            vec![],
            128
        )
        .is_err());
    }

    #[test]
    fn memory_exposure_accepts_exact_rfc6901_pointer_escapes() {
        let contract = MemoryExposureContract::json_pointers(
            vec!["/place".into(), "/a~1b".into(), "/tilde~0key".into()],
            vec!["/weather/summary".into()],
            vec!["/code".into()],
            512,
        )
        .unwrap();
        assert_eq!(contract.schema_version(), MEMORY_EXPOSURE_SCHEMA_VERSION);
        assert_eq!(contract.max_bytes(), 512);
    }
}
