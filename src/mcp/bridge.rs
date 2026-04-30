use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;

use crate::mcp::client::McpClientManager;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{AgentKind, ToolHandler, ToolImplementation, ToolInterface};

struct McpToolHandler {
    qualified_name: String,
    manager: Arc<McpClientManager>,
}

#[async_trait::async_trait]
impl ToolHandler for McpToolHandler {
    async fn execute(&self, input: &Value) -> anyhow::Result<Value> {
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
        let iface = ToolInterface {
            name: tool.qualified_name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            output_schema: serde_json::json!({"type": "object"}),
            required_tickets: vec!["carrier".to_string()],
            allowed_agent_types: vec![AgentKind::Main, AgentKind::Subagent],
        };
        registry.register_interface(iface);

        let handler = McpToolHandler {
            qualified_name: tool.qualified_name.clone(),
            manager: manager.clone(),
        };

        let imp = ToolImplementation {
            interface_name: tool.qualified_name.clone(),
            name: tool.qualified_name.clone(),
            priority: 10,
            handler: Box::new(handler),
        };
        registry.register_implementation(imp);
    }

    Ok(())
}
