use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// An MCP server started as a stdio child process. Native MiuMiu config
/// deserializes into this type; Agent Plugins supplies already resolved paths
/// plus the client-owned plugin process context.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
/// An MCP server reached over streamable HTTP. `headers` are sent with every
/// request, typically `Authorization`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpHttpConfig {
    pub url: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
}

/// One entry of `mcp.servers` in config.json. Its fields pick the transport:
/// `command` starts a stdio child process, `url` connects over streamable
/// HTTP. Each arm rejects the other's fields, so no entry matches both.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "an MCP server must be either {\"command\", \"args\"?, \"env\"?, \"cwd\"?} for stdio or {\"url\", \"headers\"?} for streamable HTTP, with no other keys"
)]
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
