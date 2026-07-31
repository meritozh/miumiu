//! Tool type system.
//!
//! A `Tool` is the unit of tool definition: name, description, input schema,
//! permission metadata, and the handler that executes it. This replaces the
//! old `ToolInterface` + `ToolImplementation` split — a tool carries everything
//! it needs in one struct so `ToolRegistry` is just a `HashMap<String, Tool>`.

use std::sync::Arc;

use crate::runtime::graph::model::EffectClass;
use crate::runtime::run::RunContext;

/// Which kind of agent is allowed to invoke a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Main,
    Subagent,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::Main => "main",
            AgentKind::Subagent => "subagent",
        }
    }
}

impl std::fmt::Display for AgentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed invocation context passed to `ToolRegistry::execute`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationContext {
    pub agent_type: AgentKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunContext>,
    /// Durable graph-execution metadata. This is absent for ordinary chat and
    /// legacy workflow calls, preserving their existing invocation contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<GraphToolInvocationContext>,
}

impl ToolInvocationContext {
    pub fn new(agent_type: AgentKind) -> Self {
        Self {
            agent_type,
            run: None,
            graph: None,
        }
    }

    pub fn with_run(mut self, run: RunContext) -> Self {
        self.run = Some(run);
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

/// Explicit external-effect contract for a tool.
///
/// `effect_class` controls retry safety. The capability flags describe which
/// recovery operations the handler actually understands; they must not be
/// inferred from the tool name or permission tickets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ToolEffectContract {
    pub effect_class: EffectClass,
    pub supports_idempotency_key: bool,
    pub supports_reconciliation: bool,
    pub supports_compensation: bool,
}

impl ToolEffectContract {
    pub const fn new(effect_class: EffectClass) -> Self {
        Self {
            effect_class,
            supports_idempotency_key: false,
            supports_reconciliation: false,
            supports_compensation: false,
        }
    }

    pub const fn pure() -> Self {
        Self::new(EffectClass::Pure)
    }

    pub const fn read_only() -> Self {
        Self::new(EffectClass::ReadOnly)
    }

    pub const fn idempotent_write() -> Self {
        Self::new(EffectClass::IdempotentWrite)
    }

    pub const fn non_idempotent_write() -> Self {
        Self::new(EffectClass::NonIdempotentWrite)
    }

    pub const fn with_idempotency_key_support(mut self) -> Self {
        self.supports_idempotency_key = true;
        self
    }

    pub const fn with_reconciliation_support(mut self) -> Self {
        self.supports_reconciliation = true;
        self
    }

    pub const fn with_compensation_support(mut self) -> Self {
        self.supports_compensation = true;
        self
    }

    pub const fn is_automatic_retry_safe(self) -> bool {
        !matches!(self.effect_class, EffectClass::NonIdempotentWrite)
    }

    /// Whether a graph node's declaration is at least as conservative as the
    /// tool's actual contract. A caller may deliberately over-declare risk
    /// (for example, treating an unknown legacy tool as non-idempotent), but
    /// it must never under-declare it.
    pub const fn accepts_graph_declaration(self, declared: EffectClass) -> bool {
        effect_risk(declared) >= effect_risk(self.effect_class)
    }
}

const fn effect_risk(effect_class: EffectClass) -> u8 {
    match effect_class {
        EffectClass::Pure => 0,
        EffectClass::ReadOnly => 1,
        EffectClass::IdempotentWrite => 2,
        EffectClass::NonIdempotentWrite => 3,
    }
}

/// Missing effect metadata must fail safe. Dynamic/third-party integrations
/// are treated as arbitrary writes until they declare a narrower contract.
impl Default for ToolEffectContract {
    fn default() -> Self {
        Self::non_idempotent_write()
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

/// A single tool: schema + permissions + handler, all in one struct.
///
/// This replaces the old `ToolInterface` + `ToolImplementation` split. Every
/// tool has a name (unique key), human-readable description, JSON input schema,
/// optional permission tickets, allowed agent types, and the async handler.
#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// JSON Schema for the successful handler value. Graph plans pin the
    /// combined input/output contract hash and validate this schema after
    /// dispatch.
    pub output_schema: serde_json::Value,
    pub required_tickets: Vec<String>,
    pub allowed_agent_types: Vec<AgentKind>,
    pub effect: ToolEffectContract,
    pub handler: Arc<dyn ToolHandler>,
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("output_schema", &self.output_schema)
            .field("required_tickets", &self.required_tickets)
            .field("allowed_agent_types", &self.allowed_agent_types)
            .field("effect", &self.effect)
            .finish()
    }
}

/// Result of a tool execution.
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub success: bool,
    pub output: serde_json::Value,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let context = ToolInvocationContext::new(AgentKind::Main).with_graph(
            GraphToolInvocationContext::new("execution-1", "effect-1", 2),
        );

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
}
