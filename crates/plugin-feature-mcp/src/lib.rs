//! MCP feature crate.
//!
//! Owns the [`client::McpClientManager`] (stdio / streamable-http connections,
//! tool discovery, status tracking, reconnect bookkeeping) and the
//! [`bridge::McpToolBridge`] (exact MCP-tool <-> tool-registry reconciliation).
//!
//! Dependency boundary: depends on miumiu-contracts + miumiu-storage-contracts +
//! plugin-tools + nucleus-core's transport ecosystem (rmcp / reqwest13 / http /
//! sse-stream). It does NOT depend on the root crate. The nucleus
//! `McpFeaturePlugin` wiring, the 30s reconnect worker, and the MCP service-key
//! glue stay in the root crate until those service keys are relocated (Phase 7).

pub mod bridge;
pub mod client;

// ---------------------------------------------------------------------------
// Nucleus plugin + service-key glue (migrated from root `src/composition/
// plugins.rs` / `services.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use nucleus_core::{Context, Error, Plugin, ServiceKey};

use miumiu_core::FeatureScopeId;

use bridge::McpToolBridge;
use client::{McpClientManager, McpServerConfig};

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Bundle of MCP handles installed under the `miumiu/mcp` service.
pub struct McpRuntimeServices {
    pub manager: Arc<McpClientManager>,
    pub plugin_servers: Arc<BTreeMap<String, McpServerConfig>>,
    pub bridge: Arc<McpToolBridge>,
}

/// Service key under which the [`McpRuntimeServices`] bundle is registered.
pub const MCP: ServiceKey<McpRuntimeServices> = ServiceKey::new("miumiu/mcp");

/// Nucleus plugin connecting configured MCP servers, reconciling their tools
/// into the tool registry, running a 30s reconnect loop, and publishing
/// [`McpRuntimeServices`] under [`MCP`].
pub struct McpFeaturePlugin;

#[async_trait::async_trait]
impl Plugin for McpFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.mcp"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_config::CONFIG.name().to_string(),
                plugin_store::STORE.name().to_string(),
                plugin_tools::TOOLS.name().to_string(),
                plugin_extensions::EXTENSIONS.name().to_string(),
                plugin_graph::GRAPH_RUNTIME.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(plugin_config::CONFIG)?;
        let store = ctx.service_key(plugin_store::STORE)?;
        let tools = ctx.service_key(plugin_tools::TOOLS)?;
        let extensions = ctx.service_key(plugin_extensions::EXTENSIONS)?;
        let graph = ctx.service_key(plugin_graph::GRAPH_RUNTIME)?;
        let features = Arc::new(
            config
                .agents
                .default_snapshot()
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let manager = Arc::new(McpClientManager::new());
        let mut servers = extensions.mcp_servers.clone();
        for (name, server) in &config.mcp.servers {
            if servers
                .insert(name.clone(), McpServerConfig::Stdio(server.clone()))
                .is_some()
            {
                return Err(apply_error(
                    self.name(),
                    format!("duplicate MCP server id `{name}`"),
                ));
            }
        }
        let attempts = servers.iter().map(|(name, server)| {
            let manager = manager.clone();
            let name = name.clone();
            let server = server.clone();
            async move { (name.clone(), manager.connect(&name, &server).await) }
        });
        if let Ok(results) = tokio::time::timeout(
            std::time::Duration::from_secs(35),
            futures::future::join_all(attempts),
        )
        .await
        {
            for (name, result) in results {
                if let Err(error) = result {
                    tracing::warn!(server = %name, "MCP connection failed: {error}");
                }
            }
        }
        store
            .upsert_mcp_statuses(&manager.get_statuses().await)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        store
            .upsert_mcp_tools(&manager.list_tools().await)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        let bridge = Arc::new(McpToolBridge::new(
            manager.clone(),
            FeatureScopeId::new(ctx.scope()),
        ));
        bridge
            .reconcile(&tools)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        graph
            .engine
            .set_tool_snapshot(
                tools.generation(),
                plugin_graph::graph_plugin::tool_contracts(&tools, &features)?,
            )
            .await;

        let reconnect_manager = manager.clone();
        let reconnect_bridge = bridge.clone();
        let reconnect_tools = tools.clone();
        let reconnect_graph = graph.engine.clone();
        let reconnect_features = features.clone();
        let reconnect = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.tick().await;
            loop {
                interval.tick().await;
                let reconnected = reconnect_manager.reconnect_failed().await;
                match reconnect_bridge.reconcile(&reconnect_tools).await {
                    Ok(changes) if changes.changed() => {
                        if let Ok(contracts) = plugin_graph::graph_plugin::tool_contracts(
                            &reconnect_tools,
                            &reconnect_features,
                        ) {
                            reconnect_graph
                                .set_tool_snapshot(reconnect_tools.generation(), contracts)
                                .await;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!("failed to reconcile MCP tools: {error}"),
                }
                if !reconnected.is_empty() {
                    tracing::info!(servers = reconnected.len(), "MCP servers reconnected");
                }
            }
        });
        let dispose_manager = manager.clone();
        ctx.try_effect_fn(move || async move {
            reconnect.abort();
            let _ = reconnect.await;
            dispose_manager
                .disconnect_all()
                .await
                .map_err(|error| error.to_string())
        });
        ctx.provide_key(
            MCP,
            Arc::new(McpRuntimeServices {
                manager,
                plugin_servers: Arc::new(extensions.mcp_servers.clone()),
                bridge,
            }),
        )
        .await
    }
}
