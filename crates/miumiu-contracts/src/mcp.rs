use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// An MCP server started as a stdio child process. The child sees only the
/// variables in `env`, not the daemon's environment.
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

/// One entry of `mcp.servers` in config.json. `command` starts a stdio child
/// process and `url` connects over streamable HTTP. An optional `type` (`stdio`
/// or `http`, as in `.mcp.json` files) is accepted when it agrees with them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, try_from = "RawMcpServer")]
pub enum McpServerConfig {
    Stdio(McpStdioConfig),
    StreamableHttp(McpHttpConfig),
}

/// Every key either transport accepts, so one decode can say exactly which
/// combination is wrong.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMcpServer {
    #[serde(rename = "type")]
    transport: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
    cwd: Option<String>,
    url: Option<String>,
    headers: Option<HashMap<String, String>>,
}

impl TryFrom<RawMcpServer> for McpServerConfig {
    type Error = String;

    fn try_from(raw: RawMcpServer) -> Result<Self, String> {
        let stdio_only = raw.args.is_some() || raw.env.is_some() || raw.cwd.is_some();
        match (raw.transport.as_deref(), raw.command, raw.url) {
            (_, Some(_), Some(_)) => {
                Err("an MCP server has either `command` (stdio) or `url` (streamable HTTP), not both".into())
            }
            (None | Some("stdio"), Some(command), None) if raw.headers.is_none() => Ok(Self::Stdio(McpStdioConfig {
                command,
                args: raw.args.unwrap_or_default(),
                env: raw.env.unwrap_or_default(),
                cwd: raw.cwd,
            })),
            (None | Some("http"), None, Some(url)) if !stdio_only => Ok(Self::StreamableHttp(McpHttpConfig {
                url,
                headers: raw.headers.unwrap_or_default(),
            })),
            (None | Some("stdio"), Some(_), None) => Err("`headers` applies only to `url` servers".into()),
            (None | Some("http"), None, Some(_)) => Err("`args`, `env` and `cwd` apply only to `command` servers".into()),
            (Some(kind @ ("stdio" | "http")), command, _) => Err(format!(
                "`type` is `{kind}` but the server has {}",
                if command.is_some() { "`command`" } else if kind == "stdio" { "no `command`" } else { "no `url`" }
            )),
            (Some(kind), _, _) => Err(format!("`type` must be `stdio` or `http`, got `{kind}`")),
            (None, None, None) => Err("an MCP server needs `command` (stdio) or `url` (streamable HTTP)".into()),
        }
    }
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
