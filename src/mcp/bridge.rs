use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde_json::Value;

use crate::mcp::client::{McpClientManager, McpToolInfo};
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{
    AgentKind, Tool, ToolEffectContract, ToolHandler, ToolInvocationContext,
};

struct McpToolHandler {
    server_name: String,
    tool_name: String,
    manager: Arc<McpClientManager>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct McpToolReconciliation {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
}

impl McpToolReconciliation {
    pub fn changed(self) -> bool {
        self.added > 0 || self.updated > 0 || self.removed > 0
    }
}

#[derive(Default)]
struct BridgeState {
    registered: HashMap<String, McpToolInfo>,
    shadowed: HashMap<String, Tool>,
}

/// Owns the MCP-to-tool-registry lifecycle. Reconciliation is exact: tools
/// removed by a disconnected server are unregistered, changed schemas replace
/// their prior definitions, and any non-MCP tool shadowed by a name collision
/// is restored when the MCP tool disappears.
pub struct McpToolBridge {
    manager: Arc<McpClientManager>,
    reconcile_lock: tokio::sync::Mutex<()>,
    state: Mutex<BridgeState>,
}

impl McpToolBridge {
    pub fn new(manager: Arc<McpClientManager>) -> Self {
        Self {
            manager,
            reconcile_lock: tokio::sync::Mutex::new(()),
            state: Mutex::new(BridgeState::default()),
        }
    }

    pub async fn reconcile(&self, registry: &ToolRegistry) -> Result<McpToolReconciliation> {
        // Keep discovery and application in one ordered critical section. A reload and
        // the background reconnect loop may reconcile concurrently; without this gate,
        // an older discovery snapshot can finish last and overwrite the newer registry.
        let _reconcile = self.reconcile_lock.lock().await;
        let discovered = self.manager.list_tools().await;
        Ok(self.reconcile_discovered(registry, discovered))
    }

    fn reconcile_discovered(
        &self,
        registry: &ToolRegistry,
        discovered: Vec<McpToolInfo>,
    ) -> McpToolReconciliation {
        let desired = discovered
            .iter()
            .cloned()
            .map(|tool| (tool.qualified_name.clone(), tool))
            .collect::<HashMap<_, _>>();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let mut result = McpToolReconciliation::default();

        let removed = state
            .registered
            .keys()
            .filter(|name| !desired.contains_key(*name))
            .cloned()
            .collect::<Vec<_>>();
        for name in removed {
            registry.unregister_shared(&name);
            if let Some(tool) = state.shadowed.remove(&name) {
                registry.register_shared(tool);
            }
            result.removed += 1;
        }

        for tool in &discovered {
            match state.registered.get(&tool.qualified_name) {
                None => {
                    let prior = registry.replace_shared(imported_tool(self.manager.clone(), tool));
                    if let Some(prior) = prior {
                        state.shadowed.insert(tool.qualified_name.clone(), prior);
                    }
                    result.added += 1;
                }
                Some(previous) if previous != tool => {
                    registry.register_shared(imported_tool(self.manager.clone(), tool));
                    result.updated += 1;
                }
                Some(_) => {}
            }
        }

        state.registered = desired;
        result
    }
}

#[async_trait::async_trait]
impl ToolHandler for McpToolHandler {
    async fn execute(
        &self,
        input: &Value,
        _context: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        self.manager
            .call_tool(&self.server_name, &self.tool_name, input.clone())
            .await
    }
}

fn imported_tool(manager: Arc<McpClientManager>, tool: &McpToolInfo) -> Tool {
    let handler = McpToolHandler {
        server_name: tool.server_name.clone(),
        tool_name: tool.tool_name.clone(),
        manager,
    };

    Tool {
        name: tool.qualified_name.clone(),
        description: tool.description.clone(),
        input_schema: tool.input_schema.clone(),
        // MCP currently exposes no portable successful-result schema.
        output_schema: serde_json::json!({}),
        required_tickets: vec!["carrier".to_string()],
        allowed_agent_types: vec![AgentKind::Main, AgentKind::Subagent],
        // MCP does not expose a standard effect or recovery contract.
        // Treat every imported tool as an arbitrary write until the
        // protocol metadata can make a narrower declaration.
        effect: ToolEffectContract::non_idempotent_write(),
        memory_exposure: crate::tools::types::MemoryExposureContract::none(),
        handler: Arc::new(handler),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::house::broker::House;

    fn tool(name: &str, description: &str) -> McpToolInfo {
        McpToolInfo {
            server_name: "server".to_string(),
            tool_name: name.to_string(),
            qualified_name: format!("server:{name}"),
            description: description.to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    fn local_tool(name: &str) -> Tool {
        struct Handler;
        #[async_trait::async_trait]
        impl ToolHandler for Handler {
            async fn execute(
                &self,
                _input: &Value,
                _context: &ToolInvocationContext,
            ) -> anyhow::Result<Value> {
                Ok(Value::Null)
            }
        }

        Tool {
            name: name.to_string(),
            description: "local".to_string(),
            input_schema: serde_json::json!({}),
            output_schema: serde_json::json!({}),
            required_tickets: Vec::new(),
            allowed_agent_types: vec![AgentKind::Main],
            effect: ToolEffectContract::pure(),
            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
            handler: Arc::new(Handler),
        }
    }

    #[test]
    fn reconciliation_adds_updates_removes_and_restores_shadowed_tools() {
        let manager = Arc::new(McpClientManager::new());
        let bridge = McpToolBridge::new(manager);
        let registry = ToolRegistry::new(Arc::new(House::new(Vec::new())));
        registry.register_shared(local_tool("server:alpha"));

        let added = bridge.reconcile_discovered(&registry, vec![tool("alpha", "first")]);
        assert_eq!(added.added, 1);
        assert_eq!(registry.get("server:alpha").unwrap().description, "first");

        let updated = bridge.reconcile_discovered(&registry, vec![tool("alpha", "second")]);
        assert_eq!(updated.updated, 1);
        assert_eq!(registry.get("server:alpha").unwrap().description, "second");

        let removed = bridge.reconcile_discovered(&registry, Vec::new());
        assert_eq!(removed.removed, 1);
        assert_eq!(registry.get("server:alpha").unwrap().description, "local");
    }
}
