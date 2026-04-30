/// Which kind of agent is allowed to invoke a tool. Replaces the previous
/// `Vec<String>` of stringly-typed agent labels — a typo in the string
/// silently denied every call.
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

#[derive(Debug, Clone)]
pub struct ToolInterface {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub output_schema: serde_json::Value,
    pub required_tickets: Vec<String>,
    pub allowed_agent_types: Vec<AgentKind>,
}

/// Typed invocation context passed to `ToolRegistry::execute`. Replaces the
/// hand-built `json!({"agentType": "main"})` payload that callers used to
/// stuff into a `serde_json::Value`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationContext {
    pub agent_type: AgentKind,
}

pub struct ToolImplementation {
    pub interface_name: String,
    pub name: String,
    pub priority: i32,
    pub handler: Box<dyn ToolHandler>,
}

impl std::fmt::Debug for ToolImplementation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolImplementation")
            .field("interface_name", &self.interface_name)
            .field("name", &self.name)
            .field("priority", &self.priority)
            .finish()
    }
}

#[async_trait::async_trait]
pub trait ToolHandler: Send + Sync {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value>;
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub success: bool,
    pub output: serde_json::Value,
    pub error: Option<String>,
}
