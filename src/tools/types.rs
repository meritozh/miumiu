//! Tool type system.
//!
//! A `Tool` is the unit of tool definition: name, description, input schema,
//! owning feature, effect metadata, and the handler that executes it.

use std::sync::Arc;

use crate::features::{FeatureScopeId, FeatureSnapshot};
#[cfg(test)]
use crate::runtime::graph::model::EffectClass;
use crate::runtime::run::RunContext;

pub use miumiu_core::tool::*;

/// Typed invocation context passed to `ToolSetSnapshot::execute`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationContext {
    #[serde(skip)]
    pub(crate) attempt_abort: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[serde(skip)]
    pub(crate) user_turn: Option<crate::runtime::context::UserTurnHandle>,
    #[serde(skip)]
    pub(crate) execution: Option<crate::runtime::execution::ExecutionHandle>,
    /// The harness attempt that dispatched the call, if one did.
    #[serde(skip)]
    pub(crate) attempt: Option<crate::harness::native::DispatchAttempt>,
    /// The call's own record in its turn's history, when the turn keeps
    /// one: what an agent call the tool makes depends on.
    #[serde(skip)]
    pub(crate) call_record: Option<mmdb::context::RecordPin>,
    /// The run control of the turn that made the call, when a turn did: an
    /// agent call the tool makes may spend what it has left, and is charged
    /// back to it.
    #[serde(skip)]
    pub(crate) run_control: Option<Arc<crate::llm::providers::agent_loop::AgentRunControl>>,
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
            execution: None,
            attempt: None,
            call_record: None,
            run_control: None,
            user_turn: None,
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

    pub fn with_run(mut self, run: RunContext) -> Self {
        self.run = Some(run);
        self
    }

    pub(crate) fn with_execution(
        mut self,
        execution: Option<crate::runtime::execution::ExecutionHandle>,
    ) -> Self {
        self.execution = execution;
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

    pub(crate) fn stopped(&self) -> bool {
        self.attempt_abort
            .as_ref()
            .is_some_and(|v| v.load(std::sync::atomic::Ordering::SeqCst))
            || self
                .execution
                .as_ref()
                .is_some_and(|lease| lease.stopped().is_some())
    }

    pub fn run_id(&self) -> Option<&str> {
        self.run.as_ref().map(|run| run.run_id.as_str())
    }

    pub fn idempotency_key(&self) -> Option<&str> {
        self.graph
            .as_ref()
            .map(|graph| graph.idempotency_key.as_str())
            .or(self.invocation_id.as_deref())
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
    /// Frontend tools are visible only to a live admitted human root turn.
    fn requires_user_turn(&self) -> bool {
        false
    }

    /// Whether a call of this tool makes one agent call keyed by the call's
    /// id under its run (`ChildCall::of`). The attempt that dispatches the
    /// call records that child with the call's intent, before the tool runs.
    fn calls_child(&self) -> bool {
        false
    }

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

pub type Tool = miumiu_contracts::tool::Tool<Arc<dyn ToolHandler>>;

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

impl ToolResult {
    pub(crate) fn rejected(error: impl Into<String>) -> Self {
        Self {
            context_sources: Vec::new(),
            success: false,
            output: serde_json::Value::Null,
            outcome: ToolOutcome::RejectedBeforeDispatch,
            error: Some(error.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DerivedToolOutput {
    pub value: serde_json::Value,
    pub sources: Vec<mmdb::context::RecordPin>,
}

pub(crate) fn merge_context_sources(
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

    #[test]
    fn effect_contracts_enforce_invariants() {
        let effect = ToolEffectContract::default();
        assert_eq!((effect.effect_class, effect.effect_class.is_retry_safe(), effect.supports_idempotency_key), (EffectClass::NonIdempotentWrite, false, false));

        let ctx = ToolInvocationContext::global(&crate::features::standard_snapshot())
            .with_graph(GraphToolInvocationContext::new("execution-1", "effect-1", 2));
        assert_eq!(ctx.idempotency_key(), Some("effect-1"));

        let idemp = ToolEffectContract::idempotent_write().with_idempotency_key_support();
        assert_eq!(serde_json::to_value(idemp).unwrap()["effectClass"], "idempotentWrite");
        assert!(ToolEffectContract::read_only().accepts_graph_declaration(EffectClass::NonIdempotentWrite));
        assert!(!ToolEffectContract::non_idempotent_write().accepts_graph_declaration(EffectClass::ReadOnly));
        assert_eq!(ToolOutcome::dispatched_failure(ToolEffectContract::read_only()), ToolOutcome::FailedNoEffect);
        assert_eq!(ToolOutcome::dispatched_failure(ToolEffectContract::idempotent_write()), ToolOutcome::EffectUnknown);
    }
}
