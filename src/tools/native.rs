use super::types::{Tool, ToolHandler, ToolInvocationContext};
use miumiu_contracts::tool::{NativeHandler, NativeTool};
use std::sync::Arc;
struct Handler(Arc<dyn NativeHandler>);
#[async_trait::async_trait]
impl ToolHandler for Handler {
    fn prepare_approval(
        &self,
        input: &serde_json::Value,
    ) -> anyhow::Result<Option<miumiu_contracts::tool::PreparedEffect<Arc<dyn ToolHandler>>>> {
        Ok(self
            .0
            .prepare_approval(input)?
            .map(|p| miumiu_contracts::tool::PreparedEffect {
                effective_input: p.effective_input,
                description: p.description,
                handler: Arc::new(Handler(p.handler)) as Arc<dyn ToolHandler>,
            }))
    }
    fn effect_input(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        self.0.effect_input(input)
    }
    async fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        self.0.execute(input, &|| ctx.stopped()).await
    }
}
pub(crate) fn bind(tool: NativeTool) -> Tool {
    tool.map_handler(|h| Arc::new(Handler(h)) as Arc<dyn ToolHandler>)
}
