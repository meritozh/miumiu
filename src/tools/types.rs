//! Tool type system.
//!
//! A `Tool` is the unit of tool definition: name, description, input schema,
//! permission metadata, and the handler that executes it. This replaces the
//! old `ToolInterface` + `ToolImplementation` split — a tool carries everything
//! it needs in one struct so `ToolRegistry` is just a `HashMap<String, Tool>`.

use std::sync::Arc;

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
}

impl ToolInvocationContext {
    pub fn new(agent_type: AgentKind) -> Self {
        Self {
            agent_type,
            run: None,
        }
    }

    pub fn with_run(mut self, run: RunContext) -> Self {
        self.run = Some(run);
        self
    }

    pub fn run_id(&self) -> Option<&str> {
        self.run.as_ref().map(|run| run.run_id.as_str())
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
    pub required_tickets: Vec<String>,
    pub allowed_agent_types: Vec<AgentKind>,
    pub handler: Arc<dyn ToolHandler>,
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("required_tickets", &self.required_tickets)
            .field("allowed_agent_types", &self.allowed_agent_types)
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
