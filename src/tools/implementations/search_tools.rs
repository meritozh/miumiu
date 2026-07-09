use crate::tools::registry::ToolRegistry;
use crate::tools::types::{AgentKind, Tool, ToolHandler};
use std::sync::Arc;

struct WebSearchHandler;
#[async_trait::async_trait]
impl ToolHandler for WebSearchHandler {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let query = input["query"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing query"))?;
        Ok(serde_json::json!({
            "results": [],
            "note": format!("web_search for '{query}' — requires external API integration")
        }))
    }
}

struct WebFetchHandler;
#[async_trait::async_trait]
impl ToolHandler for WebFetchHandler {
    async fn execute(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let url = input["url"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing url"))?;
        Ok(serde_json::json!({
            "content": "",
            "note": format!("web_fetch for '{url}' — requires external HTTP client integration")
        }))
    }
}

/// Register search tools (web_search, web_fetch) as complete `Tool` structs.
pub fn register_search_tools(registry: &mut ToolRegistry) {
    let main_only = vec![AgentKind::Main];

    registry.register(Tool {
        name: "web_search".into(),
        description: "Web search".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "query": { "type": "string" } },
            "required": ["query"],
        }),
        required_tickets: vec!["carrier".into()],
        allowed_agent_types: main_only.clone(),
        handler: Arc::new(WebSearchHandler),
    });

    registry.register(Tool {
        name: "web_fetch".into(),
        description: "Fetch URL content".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "url": { "type": "string" } },
            "required": ["url"],
        }),
        required_tickets: vec!["carrier".into()],
        allowed_agent_types: main_only,
        handler: Arc::new(WebFetchHandler),
    });
}
