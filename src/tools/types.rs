
#[derive(Debug, Clone)]
pub struct ToolInterface {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub output_schema: serde_json::Value,
    pub required_tickets: Vec<String>,
    pub allowed_agent_types: Vec<String>,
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

pub trait ToolHandler: Send + Sync {
    fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value>;
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub success: bool,
    pub output: serde_json::Value,
    pub error: Option<String>,
}
