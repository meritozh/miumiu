//! MCP connection persistence records.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Information about a discovered MCP tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolInfo {
    pub server_name: String,
    pub tool_name: String,
    pub qualified_name: String, // "serverName:toolName"
    pub description: String,
    pub input_schema: Value,
}

/// Connection status of a single MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectionStatus {
    pub server_name: String,
    pub connected: bool,
    pub error: Option<String>,
    pub tool_count: usize,
}
