use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde_json::Value;

use crate::client::{McpClientManager, McpToolInfo};
use miumiu_contracts::features::EXTENSION_MCP;
use miumiu_core::{FeatureId, FeatureInstanceId, FeatureScopeId};
use plugin_tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use plugin_tools::{ToolRegistration, ToolRegistry};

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
    registrations: HashMap<String, ToolRegistration>,
}

/// Owns the MCP-to-tool-registry lifecycle. Reconciliation is exact: tools
/// removed by a disconnected server are unregistered, changed schemas replace
/// their prior definitions, and same-scope name collisions fail closed.
pub struct McpToolBridge {
    manager: Arc<McpClientManager>,
    scope: FeatureScopeId,
    reconcile_lock: tokio::sync::Mutex<()>,
    state: Mutex<BridgeState>,
}

impl McpToolBridge {
    pub fn new(manager: Arc<McpClientManager>, scope: FeatureScopeId) -> Self {
        Self {
            manager,
            scope,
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
        self.reconcile_discovered(registry, discovered)
    }

    fn reconcile_discovered(
        &self,
        registry: &ToolRegistry,
        discovered: Vec<McpToolInfo>,
    ) -> Result<McpToolReconciliation> {
        let mut desired = BTreeMap::new();
        for tool in discovered {
            let name = tool.qualified_name.clone();
            anyhow::ensure!(
                desired.insert(name.clone(), tool).is_none(),
                "duplicate discovered MCP tool `{name}`"
            );
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let result = McpToolReconciliation {
            removed: state
                .registered
                .keys()
                .filter(|name| !desired.contains_key(*name))
                .count(),
            added: desired
                .keys()
                .filter(|name| !state.registered.contains_key(*name))
                .count(),
            updated: desired
                .iter()
                .filter(|(name, tool)| state.registered.get(*name) != Some(*tool))
                .filter(|(name, _)| state.registered.contains_key(*name))
                .count(),
        };
        if !result.changed() {
            return Ok(result);
        }

        let desired_tools = desired
            .iter()
            .map(|(name, tool)| (name.clone(), imported_tool(self.manager.clone(), tool)))
            .collect::<BTreeMap<_, _>>();
        let registrations = registry.replace_scoped_set(
            self.scope,
            FeatureInstanceId::new(EXTENSION_MCP).expect("static feature instance id is valid"),
            &state.registrations,
            desired_tools,
        )?;

        state.registered = desired.into_iter().collect();
        state.registrations = registrations;
        debug_assert_eq!(
            state
                .registered
                .keys()
                .collect::<std::collections::BTreeSet<_>>(),
            state
                .registrations
                .keys()
                .collect::<std::collections::BTreeSet<_>>()
        );
        Ok(result)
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
        feature: FeatureId::new(EXTENSION_MCP).expect("static feature id is valid"),
        // MCP does not expose a standard effect or recovery contract.
        // Treat every imported tool as an arbitrary write until the
        // protocol metadata can make a narrower declaration.
        effect: ToolEffectContract::non_idempotent_write(),
        memory_exposure: plugin_tools::types::MemoryExposureContract::none(),
        handler: Arc::new(handler),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            feature: FeatureId::new(EXTENSION_MCP).unwrap(),
            effect: ToolEffectContract::pure(),
            memory_exposure: plugin_tools::types::MemoryExposureContract::none(),
            handler: Arc::new(Handler),
        }
    }

    #[test]
    fn reconciliation_adds_updates_and_removes_owned_tools() {
        let manager = Arc::new(McpClientManager::new());
        let scope = FeatureScopeId::new(7);
        let bridge = McpToolBridge::new(manager, scope);
        let registry = ToolRegistry::new();

        let added = bridge
            .reconcile_discovered(&registry, vec![tool("alpha", "first")])
            .unwrap();
        assert_eq!(added.added, 1);
        assert_eq!(
            registry
                .snapshot(scope, &miumiu_contracts::features::standard_snapshot())
                .get("server:alpha")
                .unwrap()
                .description,
            "first"
        );

        let updated = bridge
            .reconcile_discovered(&registry, vec![tool("alpha", "second")])
            .unwrap();
        assert_eq!(updated.updated, 1);
        assert_eq!(
            registry
                .snapshot(scope, &miumiu_contracts::features::standard_snapshot())
                .get("server:alpha")
                .unwrap()
                .description,
            "second"
        );

        let removed = bridge.reconcile_discovered(&registry, Vec::new()).unwrap();
        assert_eq!(removed.removed, 1);
        assert!(registry
            .snapshot(scope, &miumiu_contracts::features::standard_snapshot())
            .get("server:alpha")
            .is_none());
    }

    #[test]
    fn reconciliation_rejects_same_scope_name_collisions() {
        let manager = Arc::new(McpClientManager::new());
        let scope = FeatureScopeId::new(7);
        let bridge = McpToolBridge::new(manager, scope);
        let registry = ToolRegistry::new();
        let _local = registry
            .register_scoped(scope, local_tool("server:alpha"))
            .unwrap();

        assert!(bridge
            .reconcile_discovered(&registry, vec![tool("alpha", "first")])
            .is_err());
    }

    #[test]
    fn failed_reconciliation_leaves_registry_and_bridge_state_unchanged() {
        let manager = Arc::new(McpClientManager::new());
        let scope = FeatureScopeId::new(7);
        let bridge = McpToolBridge::new(manager, scope);
        let registry = ToolRegistry::new();
        bridge
            .reconcile_discovered(&registry, vec![tool("alpha", "first")])
            .unwrap();
        let _collision = registry
            .register_scoped(scope, local_tool("server:beta"))
            .unwrap();
        let generation_before = registry.generation();

        assert!(bridge
            .reconcile_discovered(
                &registry,
                vec![tool("gamma", "new"), tool("beta", "collision")],
            )
            .is_err());

        let snapshot = registry.snapshot(scope, &miumiu_contracts::features::standard_snapshot());
        assert_eq!(registry.generation(), generation_before);
        assert!(snapshot.get("server:alpha").is_some());
        assert!(snapshot.get("server:gamma").is_none());
        assert_eq!(
            bridge
                .reconcile_discovered(&registry, vec![tool("alpha", "first")])
                .unwrap(),
            McpToolReconciliation::default()
        );
    }
}
