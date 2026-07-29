use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;

use crate::mcp::client::McpClientManager;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{AgentKind, Tool, ToolHandler, ToolInvocationContext};

struct McpToolHandler {
    qualified_name: String,
    manager: Arc<McpClientManager>,
}

#[async_trait::async_trait]
impl ToolHandler for McpToolHandler {
    async fn execute(
        &self,
        input: &Value,
        _context: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        self.manager
            .call_tool(&self.qualified_name, input.clone())
            .await
    }
}

pub async fn register_mcp_tools(
    manager: Arc<McpClientManager>,
    registry: &mut ToolRegistry,
) -> Result<()> {
    let tools = manager.list_tools().await;

    for tool in &tools {
        let handler = McpToolHandler {
            qualified_name: tool.qualified_name.clone(),
            manager: manager.clone(),
        };

        registry.register(Tool {
            name: tool.qualified_name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            required_tickets: vec!["carrier".to_string()],
            allowed_agent_types: vec![AgentKind::Main, AgentKind::Subagent],
            handler: Arc::new(handler),
        });
    }

    Ok(())
}
