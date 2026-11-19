use super::{
    registry::ToolRegistry,
    types::{Tool, ToolHandler, ToolInvocationContext},
};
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
impl miumiu_contracts::scope::FeatureScopes for ToolRegistry {
    fn for_component(&self, component: nucleus_core::ScopeId) -> miumiu_core::FeatureScopeId {
        self.scope_for_component(component)
    }
}

impl miumiu_contracts::tool::NativeRegistry for ToolRegistry {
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
