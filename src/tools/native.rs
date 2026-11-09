use super::{
    registry::ToolRegistry,
    types::{Tool, ToolHandler, ToolInvocationContext},
};
use plugin_tools::{NativeHandler, NativeTool};
use std::sync::Arc;
struct Handler(Arc<dyn NativeHandler>);
#[async_trait::async_trait]
impl ToolHandler for Handler {
    fn effect_input(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        self.0.effect_input(input)
    }
    async fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        self.0
            .execute(input, &|| {
                ctx.execution
                    .as_ref()
                    .is_some_and(|lease| lease.stopped().is_some())
            })
            .await
    }
}
pub(crate) fn bind(tool: NativeTool) -> Tool {
    tool.map_handler(|h| Arc::new(Handler(h)) as Arc<dyn ToolHandler>)
}
impl plugin_tools::NativeRegistry for ToolRegistry {
    fn install(
        &self,
        scope: nucleus_core::ScopeId,
        tools: Vec<NativeTool>,
    ) -> anyhow::Result<Box<dyn Send + Sync>> {
        let scope = self.scope_for_component(scope);
        let leases = tools
            .into_iter()
            .map(|t| self.register_scoped(scope, bind(t)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Box::new(leases))
    }
}
