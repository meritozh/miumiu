//! MCP server configuration DTOs.
//!
//! Moved from the root package (Phase 2) so plugin-config can deserialize the
//! `mcp.servers` section of config.json without depending on the root package.
//! The runtime MCP client manager itself stays in the root package for now.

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
