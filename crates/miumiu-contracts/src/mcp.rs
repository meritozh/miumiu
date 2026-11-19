use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Configuration for connecting to an MCP server via stdio transport. Native
/// MiuMiu config deserializes into this type; Agent Plugins supplies already
/// resolved paths plus the client-owned plugin process context.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpStdioConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip)]
    pub plugin: Option<PluginProcessContext>,
}

#[derive(Debug, Clone)]
pub struct PluginProcessContext {
    pub root: String,
    pub data: String,
    pub cwd_boundary: PluginCwdBoundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginCwdBoundary {
    Root,
    Data,
}

use serde_json::Value;
#[derive(Debug, Clone)]
pub struct McpHttpConfig {
    pub url: String,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub enum McpServerConfig {
    Stdio(McpStdioConfig),
    StreamableHttp(McpHttpConfig),
}

impl From<McpStdioConfig> for McpServerConfig {
    fn from(config: McpStdioConfig) -> Self {
        Self::Stdio(config)
    }
}

// ---------------------------------------------------------------------------
// Tool / status types
// ---------------------------------------------------------------------------

/// Information about a discovered MCP tool.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolInfo {
    pub server_name: String,
    pub tool_name: String,
    pub qualified_name: String, // "serverName:toolName"
    pub description: String,
    pub input_schema: Value,
}

/// Connection status of a single MCP server.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectionStatus {
    pub server_name: String,
    pub connected: bool,
    pub error: Option<String>,
    pub tool_count: usize,
}

/// The bridge sees only discovered tools and can invoke one by its exact server/tool identity.
#[async_trait::async_trait]
pub trait McpTools: Send + Sync {
    async fn list_tools(&self) -> Vec<McpToolInfo>;
    async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        args: Value,
    ) -> anyhow::Result<Value>;
}
