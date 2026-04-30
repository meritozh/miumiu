use crate::tools::registry::ToolRegistry;
use crate::tools::types::{ToolHandler, ToolImplementation};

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

pub fn register_search_tools(registry: &mut ToolRegistry) {
    registry.register_implementation(ToolImplementation {
        interface_name: "web_search".to_string(),
        name: "web_search_default".to_string(),
        priority: 0,
        handler: Box::new(WebSearchHandler),
    });
    registry.register_implementation(ToolImplementation {
        interface_name: "web_fetch".to_string(),
        name: "web_fetch_default".to_string(),
        priority: 0,
        handler: Box::new(WebFetchHandler),
    });
}
