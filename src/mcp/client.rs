use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use rmcp::model::CallToolRequestParams;
use rmcp::transport::TokioChildProcess;
use rmcp::{RoleClient, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::Mutex;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Configuration for connecting to an MCP server via stdio transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpStdioConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

// ---------------------------------------------------------------------------
// Tool / status types
// ---------------------------------------------------------------------------

/// Information about a discovered MCP tool.
#[derive(Debug, Clone)]
pub struct McpToolInfo {
    pub server_name: String,
    pub tool_name: String,
    pub qualified_name: String, // "serverName:toolName"
    pub description: String,
    pub input_schema: Value,
}

/// Connection status of a single MCP server.
#[derive(Debug, Clone)]
pub struct McpConnectionStatus {
    pub server_name: String,
    pub connected: bool,
    pub error: Option<String>,
    pub tool_count: usize,
}

// ---------------------------------------------------------------------------
// Internal connection state
// ---------------------------------------------------------------------------

struct ConnectionState {
    config: McpStdioConfig,
    service: Option<rmcp::service::RunningService<RoleClient, ()>>,
    tools: Vec<McpToolInfo>,
    error: Option<String>,
    reconnect_attempts: u32,
    last_reconnect: Option<Instant>,
}

// ---------------------------------------------------------------------------
// McpClientManager
// ---------------------------------------------------------------------------

/// Manages multiple MCP server connections and provides tool discovery / invocation.
///
/// Cloning is cheap — the internal state is shared via `Arc<Mutex<…>>`.
#[derive(Clone)]
pub struct McpClientManager {
    states: Arc<Mutex<HashMap<String, ConnectionState>>>,
}

impl McpClientManager {
    pub fn new() -> Self {
        Self {
            states: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    // -----------------------------------------------------------------------
    // connect
    // -----------------------------------------------------------------------

    /// Connect to an MCP server via stdio transport, discover its tools, and
    /// cache them under `name`.
    pub async fn connect(&self, name: &str, config: &McpStdioConfig) -> Result<()> {
        let service = Self::spawn_service(name, config).await?;
        let tools = Self::fetch_tools(&service, name).await?;

        let mut states = self.states.lock().await;
        states.insert(
            name.to_string(),
            ConnectionState {
                config: config.clone(),
                service: Some(service),
                tools,
                error: None,
                reconnect_attempts: 0,
                last_reconnect: None,
            },
        );

        Ok(())
    }

    /// Spawn a new MCP service from the given config.
    async fn spawn_service(
        name: &str,
        config: &McpStdioConfig,
    ) -> Result<rmcp::service::RunningService<RoleClient, ()>> {
        let mut cmd = Command::new(&config.command);
        cmd.args(&config.args);
        cmd.env_clear();
        for (k, v) in &config.env {
            cmd.env(k, v);
        }

        let transport = TokioChildProcess::new(cmd)
            .context(format!("failed to spawn MCP server '{name}'"))?;

        let service = ()
            .serve(transport)
            .await
            .context(format!("failed to connect to MCP server '{name}'"))?;

        Ok(service)
    }

    pub async fn record_error(&self, name: &str, error: String) {
        let mut states = self.states.lock().await;
        if let Some(state) = states.get_mut(name) {
            state.service = None;
            state.tools = Vec::new();
            state.error = Some(error);
        } else {
            // Unknown server — can't reconnect without a config.
            states.insert(
                name.to_string(),
                ConnectionState {
                    config: McpStdioConfig {
                        command: String::new(),
                        args: Vec::new(),
                        env: HashMap::new(),
                    },
                    service: None,
                    tools: Vec::new(),
                    error: Some(error),
                    reconnect_attempts: 0,
                    last_reconnect: None,
                },
            );
        }
    }

    // -----------------------------------------------------------------------
    // reconnection
    // -----------------------------------------------------------------------

    /// Attempt to reconnect a single server by name. Returns the new tool list
    /// on success so callers can re-register them.
    pub async fn reconnect(&self, name: &str) -> Result<Vec<McpToolInfo>> {
        let config = {
            let mut states = self.states.lock().await;
            let state = states
                .get_mut(name)
                .context(format!("server '{name}' not found"))?;

            if state.config.command.is_empty() {
                anyhow::bail!("no config stored for server '{name}'");
            }

            // Cancel any stale service before reconnecting.
            if let Some(svc) = state.service.take() {
                let _ = svc.cancel().await;
            }

            state.reconnect_attempts += 1;
            state.last_reconnect = Some(Instant::now());
            state.config.clone()
        };

        let service = Self::spawn_service(name, &config).await?;
        let tools = Self::fetch_tools(&service, name).await?;

        let mut states = self.states.lock().await;
        if let Some(state) = states.get_mut(name) {
            state.service = Some(service);
            state.tools = tools.clone();
            state.error = None;
        }

        Ok(tools)
    }

    /// Reconnect every server that is currently disconnected. Returns a map of
    /// server name → new tool list for servers that successfully reconnected.
    ///
    /// Uses exponential backoff: skips servers whose last reconnect attempt was
    /// too recent based on `min_interval_secs * 2^attempts` (capped at 300s).
    pub async fn reconnect_failed(&self) -> HashMap<String, Vec<McpToolInfo>> {
        let mut reconnected = HashMap::new();
        let names: Vec<String> = {
            let states = self.states.lock().await;
            states
                .iter()
                .filter(|(_, s)| s.service.is_none() && !s.config.command.is_empty())
                .map(|(n, _)| n.clone())
                .collect()
        };

        for name in names {
            // Check backoff.
            {
                let states = self.states.lock().await;
                if let Some(state) = states.get(&name) {
                    if let Some(last) = state.last_reconnect {
                        let backoff = Self::reconnect_backoff_secs(state.reconnect_attempts);
                        if last.elapsed().as_secs() < backoff {
                            continue;
                        }
                    }
                }
            }

            match self.reconnect(&name).await {
                Ok(tools) => {
                    tracing::info!("reconnected MCP server '{name}' ({} tools)", tools.len());
                    reconnected.insert(name, tools);
                }
                Err(e) => {
                    tracing::warn!("failed to reconnect MCP server '{name}': {e}");
                    // Update error message.
                    let mut states = self.states.lock().await;
                    if let Some(state) = states.get_mut(&name) {
                        state.error = Some(e.to_string());
                    }
                }
            }
        }

        reconnected
    }

    /// Exponential backoff: 5s * 2^attempts, capped at 300s.
    fn reconnect_backoff_secs(attempts: u32) -> u64 {
        let base: u64 = 5;
        let factor: u32 = attempts.min(6); // cap at 2^6 = 64 → 320s, but we cap at 300
        (base * (1u64 << factor)).min(300)
    }

    // -----------------------------------------------------------------------
    // disconnect / disconnect_all
    // -----------------------------------------------------------------------

    /// Disconnect a single named server.
    pub async fn disconnect(&self, name: &str) -> Result<()> {
        let mut states = self.states.lock().await;
        if let Some(state) = states.get_mut(name) {
            if let Some(svc) = state.service.take() {
                let _ = svc.cancel().await;
            }
            state.tools.clear();
            state.error = None;
        }
        Ok(())
    }

    /// Disconnect all servers.
    pub async fn disconnect_all(&self) -> Result<()> {
        let mut states = self.states.lock().await;
        for state in states.values_mut() {
            if let Some(svc) = state.service.take() {
                let _ = svc.cancel().await;
            }
            state.tools.clear();
            state.error = None;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // discover_tools
    // -----------------------------------------------------------------------

    /// Re-discover tools from a connected server and return them.
    pub async fn discover_tools(&self, name: &str) -> Result<Vec<McpToolInfo>> {
        let states = self.states.lock().await;
        let state = states
            .get(name)
            .context(format!("server '{name}' not found"))?;
        let service = state
            .service
            .as_ref()
            .context(format!("server '{name}' not connected"))?;

        Self::fetch_tools(service, name).await
    }

    // -----------------------------------------------------------------------
    // call_tool
    // -----------------------------------------------------------------------

    /// Invoke a tool by its qualified name (`"serverName:toolName"`).
    pub async fn call_tool(&self, qualified_name: &str, args: Value) -> Result<Value> {
        let (server_name, tool_name) = qualified_name
            .split_once(':')
            .context(format!("invalid qualified tool name: {qualified_name}"))?;

        let tool_name = tool_name.to_string();

        // Try the call. If it fails with a connection error, mark the server as
        // disconnected so the background reconnection task will pick it up.
        let result = {
            let states = self.states.lock().await;
            let state = states
                .get(server_name)
                .context(format!("server '{server_name}' not found"))?;
            let service = state
                .service
                .as_ref()
                .context(format!("server '{server_name}' not connected"))?;

            let arguments = args.as_object().cloned().unwrap_or_default();
            service
                .call_tool(CallToolRequestParams::new(tool_name).with_arguments(arguments))
                .await
        };

        match result {
            Ok(result) => {
                let output = serde_json::to_value(&result)?;
                Ok(output)
            }
            Err(e) => {
                // Mark as disconnected — the reconnection task will attempt to
                // bring it back.
                let msg = e.to_string();
                self.record_error(server_name, msg.clone()).await;
                Err(anyhow::anyhow!(
                    "tool call '{qualified_name}' failed (server disconnected): {msg}"
                ))
            }
        }
    }

    // -----------------------------------------------------------------------
    // helpers
    // -----------------------------------------------------------------------

    /// Get connection statuses for all servers.
    pub async fn get_statuses(&self) -> Vec<McpConnectionStatus> {
        let states = self.states.lock().await;
        states
            .iter()
            .map(|(name, state)| McpConnectionStatus {
                server_name: name.clone(),
                connected: state.service.is_some(),
                error: state.error.clone(),
                tool_count: state.tools.len(),
            })
            .collect()
    }

    /// List all discovered tools across every connected server.
    pub async fn list_tools(&self) -> Vec<McpToolInfo> {
        let states = self.states.lock().await;
        let mut all = Vec::new();
        for state in states.values() {
            all.extend(state.tools.iter().cloned());
        }
        all
    }

    // -----------------------------------------------------------------------
    // internal
    // -----------------------------------------------------------------------

    /// Fetch the tool list from `service` and build `McpToolInfo` entries.
    async fn fetch_tools(
        service: &rmcp::service::RunningService<RoleClient, ()>,
        server_name: &str,
    ) -> Result<Vec<McpToolInfo>> {
        let result = service
            .list_tools(Default::default())
            .await
            .context(format!("failed to list tools from '{server_name}'"))?;

        let tools = result
            .tools
            .into_iter()
            .map(|t| {
                let qualified_name = format!("{server_name}:{}", t.name);
                McpToolInfo {
                    server_name: server_name.to_string(),
                    tool_name: t.name.to_string(),
                    qualified_name,
                    description: t.description.map(|d| d.to_string()).unwrap_or_default(),
                    input_schema: serde_json::to_value(&t.input_schema)
                        .unwrap_or(Value::Object(Default::default())),
                }
            })
            .collect();

        Ok(tools)
    }
}

impl Default for McpClientManager {
    fn default() -> Self {
        Self::new()
    }
}
