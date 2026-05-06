use crate::agent::dispatch::ToolDispatch;
use crate::agent::types::AgentTool;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{AgentKind, ToolInvocationContext};
use async_trait::async_trait;
use std::sync::Arc;

/// Adapter that exposes `ToolRegistry` as the agent's `ToolDispatch`. House
/// permission checks and hook events run inside `ToolRegistry::execute`, so
/// nothing in `agent/` needs to know about them.
pub struct RegistryDispatch {
    registry: Arc<ToolRegistry>,
    context: ToolInvocationContext,
}

impl RegistryDispatch {
    pub fn new(registry: Arc<ToolRegistry>, agent_type: AgentKind) -> Self {
        Self {
            registry,
            context: ToolInvocationContext { agent_type },
        }
    }
}

#[async_trait]
impl ToolDispatch for RegistryDispatch {
    fn tools(&self) -> Vec<AgentTool> {
        self.registry
            .list_available()
            .iter()
            .map(|iface| AgentTool {
                name: iface.name.clone(),
                description: iface.description.clone(),
                parameters_schema: iface.input_schema.clone(),
            })
            .collect()
    }

    async fn dispatch(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let result = self.registry.execute(name, &args, &self.context).await?;
        if result.success {
            Ok(result.output)
        } else {
            Err(anyhow::anyhow!(
                "{}",
                result.error.unwrap_or_else(|| "tool error".into())
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::engine::HookEngine;
    use crate::house::broker::House;
    use crate::tools::registry::ToolRegistry;
    use crate::tools::types::{ToolHandler, ToolImplementation, ToolInterface};

    struct EchoHandler;

    #[async_trait]
    impl ToolHandler for EchoHandler {
        async fn execute(
            &self,
            input: &serde_json::Value,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({"echoed": input}))
        }
    }

    fn build_registry_with_echo() -> Arc<ToolRegistry> {
        let hook_engine = Arc::new(HookEngine::new());
        let house = Arc::new(House::new(vec![], hook_engine.clone()));
        let mut registry = ToolRegistry::new(house, hook_engine);
        registry.register_interface(ToolInterface {
            name: "echo".into(),
            description: "echoes input".into(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: serde_json::json!({"type": "object"}),
            required_tickets: vec![],
            allowed_agent_types: vec![AgentKind::Main],
        });
        registry.register_implementation(ToolImplementation {
            interface_name: "echo".into(),
            name: "echo-default".into(),
            priority: 0,
            handler: Box::new(EchoHandler),
        });
        Arc::new(registry)
    }

    #[tokio::test]
    async fn registry_dispatch_lists_available_tools() {
        let registry = build_registry_with_echo();
        let dispatch = RegistryDispatch::new(registry, AgentKind::Main);
        let tools = dispatch.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
    }

    #[tokio::test]
    async fn registry_dispatch_round_trips_dispatch_call() {
        let registry = build_registry_with_echo();
        let dispatch = RegistryDispatch::new(registry, AgentKind::Main);
        let result = dispatch
            .dispatch("echo", serde_json::json!({"x": 1}))
            .await
            .unwrap();
        assert_eq!(result["echoed"], serde_json::json!({"x": 1}));
    }

    #[tokio::test]
    async fn registry_dispatch_unknown_tool_returns_err() {
        let registry = build_registry_with_echo();
        let dispatch = RegistryDispatch::new(registry, AgentKind::Main);
        let err = dispatch
            .dispatch("missing", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown tool"));
    }
}
