use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::model::{CallToolRequestParams, ClientJsonRpcMessage};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse,
};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{Peer, RoleClient, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Internal connection state
// ---------------------------------------------------------------------------

struct ConnectionState {
    generation: u64,
    config: McpServerConfig,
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
    next_generation: Arc<AtomicU64>,
    connect_permits: Arc<Semaphore>,
}

const MAX_CONCURRENT_MCP_CONNECTIONS: usize = 8;
const MCP_CONNECT_TIMEOUT_SECS: u64 = 30;
const MCP_REQUEST_TIMEOUT_SECS: u64 = 120;
const MCP_HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const MCP_CANCEL_TIMEOUT_SECS: u64 = 5;

/// rmcp uses the same HTTP client for finite JSON-RPC requests and the
/// standalone long-lived SSE stream. Keep those policies separate: POST and
/// DELETE requests receive a total deadline, while a healthy SSE body is not
/// forcibly expired every request-timeout interval.
#[derive(Clone)]
struct BoundedMcpHttpClient {
    request_client: reqwest13::Client,
    stream_client: reqwest13::Client,
}

impl StreamableHttpClient for BoundedMcpHttpClient {
    type Error = reqwest13::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.request_client
            .post_message(uri, message, session_id, auth_header, custom_headers)
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<(), StreamableHttpError<Self::Error>> {
        self.request_client
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<
        BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        self.stream_client
            .get_stream(uri, session_id, last_event_id, auth_header, custom_headers)
            .await
    }
}

fn revalidate_plugin_directory(path: &str, label: &str) -> Result<PathBuf> {
    let original = Path::new(path);
    let metadata = std::fs::symlink_metadata(original)
        .with_context(|| format!("failed to revalidate {label} before MCP spawn"))?;
    let canonical = std::fs::canonicalize(original)
        .with_context(|| format!("failed to revalidate {label} before MCP spawn"))?;

    // PluginProcessContext stores canonical paths established by the loader.
    // Requiring the same path and a real directory prevents replacing either
    // boundary with a symlink between validation and process launch.
    if !original.is_absolute() || !metadata.file_type().is_dir() || canonical != original {
        anyhow::bail!("{label} no longer resolves to its original plugin directory");
    }
    Ok(canonical)
}

fn prove_plugin_data_writable(path: &Path) -> Result<()> {
    static PROBE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    for _ in 0..16 {
        let sequence = PROBE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let probe = path.join(format!(
            ".miumiu-mcp-data-write-probe-{}-{sequence}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => {
                drop(file);
                std::fs::remove_file(&probe)
                    .context("PLUGIN_DATA spawn-time write probe could not be removed")?;
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).context("PLUGIN_DATA is not writable before MCP spawn");
            }
        }
    }
    anyhow::bail!("PLUGIN_DATA write probe could not reserve a collision-free file")
}

fn stdio_command(config: &McpStdioConfig) -> Result<Command> {
    let plugin_paths = config
        .plugin
        .as_ref()
        .map(|plugin| {
            let root = revalidate_plugin_directory(&plugin.root, "PLUGIN_ROOT")?;
            let data = revalidate_plugin_directory(&plugin.data, "PLUGIN_DATA")?;
            prove_plugin_data_writable(&data)?;
            Ok::<_, anyhow::Error>((root, data, plugin.cwd_boundary))
        })
        .transpose()?;

    let executable = if let Some((root, _, _)) = &plugin_paths {
        let configured = Path::new(&config.command);
        if configured.is_absolute() {
            let executable = std::fs::canonicalize(configured)
                .context("failed to revalidate plugin MCP command before spawn")?;
            if !executable.starts_with(root) || !executable.is_file() {
                anyhow::bail!(
                    "plugin MCP command no longer resolves to a regular file inside PLUGIN_ROOT"
                );
            }
            executable
        } else {
            configured.to_path_buf()
        }
    } else {
        Path::new(&config.command).to_path_buf()
    };

    let mut command = Command::new(executable);
    command.args(&config.args).env_clear();
    if config.plugin.is_some() {
        // A small client-selected base keeps bare executable lookup usable
        // without exposing the ambient process environment wholesale.
        for key in ["PATH", "PATHEXT", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    // Portable configuration overlays the selected base environment.
    command.envs(&config.env);
    if let Some((root, data, cwd_boundary)) = &plugin_paths {
        let configured_cwd = config.cwd.as_deref().map(Path::new).unwrap_or(root);
        let cwd = std::fs::canonicalize(configured_cwd)
            .context("failed to revalidate plugin MCP working directory before spawn")?;
        let expected_boundary = match cwd_boundary {
            PluginCwdBoundary::Root => root,
            PluginCwdBoundary::Data => data,
        };
        if !cwd.is_dir() || !cwd.starts_with(expected_boundary) {
            anyhow::bail!(
                "plugin MCP working directory no longer resolves inside its declared plugin boundary"
            );
        }
        command.current_dir(cwd);

        // These variables are client-owned. Set them after the portable env
        // overlay so plugin configuration can never replace them.
        command.env("PLUGIN_ROOT", root).env("PLUGIN_DATA", data);
    } else if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    Ok(command)
}

async fn cancel_service(
    name: &str,
    mut service: rmcp::service::RunningService<RoleClient, ()>,
) -> Result<()> {
    let closed = service
        .close_with_timeout(std::time::Duration::from_secs(MCP_CANCEL_TIMEOUT_SECS))
        .await
        .with_context(|| format!("failed to stop MCP server '{name}'"))?;
    if closed.is_none() {
        anyhow::bail!("MCP server '{name}' did not stop within {MCP_CANCEL_TIMEOUT_SECS}s");
    }
    Ok(())
}

impl McpClientManager {
    pub fn new() -> Self {
        Self {
            states: Arc::new(Mutex::new(HashMap::new())),
            next_generation: Arc::new(AtomicU64::new(1)),
            connect_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_CONNECTIONS)),
        }
    }

    fn allocate_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    // -----------------------------------------------------------------------
    // connect
    // -----------------------------------------------------------------------

    /// Register and connect one resolved MCP server. Configuration is recorded
    /// before remote I/O so a failed initial attempt remains reconnectable.
    pub async fn connect(&self, name: &str, config: &McpServerConfig) -> Result<()> {
        let generation = self.allocate_generation();
        let previous_service = {
            let mut states = self.states.lock().await;
            let previous_service = states.get_mut(name).and_then(|state| state.service.take());
            states.insert(
                name.to_string(),
                ConnectionState {
                    generation,
                    config: config.clone(),
                    service: None,
                    tools: Vec::new(),
                    error: None,
                    reconnect_attempts: 0,
                    last_reconnect: None,
                },
            );
            previous_service
        };
        if let Some(service) = previous_service {
            if let Err(error) = cancel_service(name, service).await {
                tracing::warn!("{error:#}");
            }
        }
        let _connect_permit = self
            .connect_permits
            .acquire()
            .await
            .context("MCP connection limiter closed")?;

        let attempt = tokio::time::timeout(
            std::time::Duration::from_secs(MCP_CONNECT_TIMEOUT_SECS),
            async {
                let service = Self::spawn_service(name, config).await?;
                let tools = Self::fetch_tools(service.peer(), name).await?;
                Ok::<_, anyhow::Error>((service, tools))
            },
        )
        .await;

        match attempt {
            Ok(Ok((service, tools))) => {
                let accepted = {
                    let mut states = self.states.lock().await;
                    if let Some(state) = states
                        .get_mut(name)
                        .filter(|state| state.generation == generation)
                    {
                        state.service = Some(service);
                        state.tools = tools;
                        state.error = None;
                        true
                    } else {
                        false
                    }
                };
                if !accepted {
                    anyhow::bail!("MCP connection attempt for '{name}' was superseded");
                }
                Ok(())
            }
            Ok(Err(error)) => {
                self.record_error(name, generation, error.to_string()).await;
                Err(error)
            }
            Err(_) => {
                let error = anyhow::anyhow!(
                    "MCP server '{name}' did not connect and list tools within {MCP_CONNECT_TIMEOUT_SECS}s"
                );
                self.record_error(name, generation, error.to_string()).await;
                Err(error)
            }
        }
    }

    /// Spawn a new MCP service from a fully resolved native or plugin config.
    async fn spawn_service(
        name: &str,
        config: &McpServerConfig,
    ) -> Result<rmcp::service::RunningService<RoleClient, ()>> {
        match config {
            McpServerConfig::Stdio(config) => {
                let cmd = stdio_command(config)?;
                let transport = TokioChildProcess::new(cmd)
                    .context(format!("failed to spawn MCP server '{name}'"))?;
                ().serve(transport)
                    .await
                    .context(format!("failed to connect to MCP server '{name}'"))
            }
            McpServerConfig::StreamableHttp(config) => {
                let stream_client = reqwest13::Client::builder()
                    .redirect(reqwest13::redirect::Policy::none())
                    .connect_timeout(std::time::Duration::from_secs(
                        MCP_HTTP_CONNECT_TIMEOUT_SECS,
                    ))
                    .build()
                    .context("failed to build redirect-safe MCP streaming client")?;
                let request_client = reqwest13::Client::builder()
                    .redirect(reqwest13::redirect::Policy::none())
                    .connect_timeout(std::time::Duration::from_secs(
                        MCP_HTTP_CONNECT_TIMEOUT_SECS,
                    ))
                    .timeout(std::time::Duration::from_secs(MCP_REQUEST_TIMEOUT_SECS))
                    .build()
                    .context("failed to build bounded MCP request client")?;
                let client = BoundedMcpHttpClient {
                    request_client,
                    stream_client,
                };
                let mut headers = HashMap::new();
                for (name, value) in &config.headers {
                    headers.insert(
                        reqwest13::header::HeaderName::from_bytes(name.as_bytes())?,
                        reqwest13::header::HeaderValue::from_str(value)?,
                    );
                }
                let transport_config =
                    StreamableHttpClientTransportConfig::with_uri(config.url.clone())
                        .custom_headers(headers);
                let transport =
                    StreamableHttpClientTransport::with_client(client, transport_config);
                ().serve(transport)
                    .await
                    .context(format!("failed to connect to MCP server '{name}'"))
            }
        }
    }

    async fn record_error(&self, name: &str, generation: u64, error: String) {
        let service = {
            let mut states = self.states.lock().await;
            let Some(state) = states
                .get_mut(name)
                .filter(|state| state.generation == generation)
            else {
                return;
            };
            state.tools.clear();
            state.error = Some(error);
            state.service.take()
        };
        if let Some(service) = service {
            if let Err(cancel_error) = cancel_service(name, service).await {
                tracing::warn!("{cancel_error:#}");
            }
        }
    }

    // -----------------------------------------------------------------------
    // reconnection
    // -----------------------------------------------------------------------

    /// Attempt to reconnect a single server by name. Returns the new tool list
    /// on success so callers can re-register them.
    pub async fn reconnect(&self, name: &str) -> Result<Vec<McpToolInfo>> {
        let generation = self.allocate_generation();
        let (config, stale_service) = {
            let mut states = self.states.lock().await;
            let state = states
                .get_mut(name)
                .context(format!("server '{name}' not found"))?;
            let stale_service = state.service.take();
            state.generation = generation;
            state.reconnect_attempts += 1;
            state.last_reconnect = Some(Instant::now());
            (state.config.clone(), stale_service)
        };
        if let Some(service) = stale_service {
            if let Err(error) = cancel_service(name, service).await {
                tracing::warn!("{error:#}");
            }
        }
        let _connect_permit = self
            .connect_permits
            .acquire()
            .await
            .context("MCP connection limiter closed")?;

        let attempt = tokio::time::timeout(
            std::time::Duration::from_secs(MCP_CONNECT_TIMEOUT_SECS),
            async {
                let service = Self::spawn_service(name, &config).await?;
                let tools = Self::fetch_tools(service.peer(), name).await?;
                Ok::<_, anyhow::Error>((service, tools))
            },
        )
        .await;

        let (service, tools) = match attempt {
            Ok(Ok(connected)) => connected,
            Ok(Err(error)) => {
                self.record_error(name, generation, error.to_string()).await;
                return Err(error);
            }
            Err(_) => {
                let error = anyhow::anyhow!(
                    "MCP server '{name}' did not reconnect within {MCP_CONNECT_TIMEOUT_SECS}s"
                );
                self.record_error(name, generation, error.to_string()).await;
                return Err(error);
            }
        };

        let accepted = {
            let mut states = self.states.lock().await;
            if let Some(state) = states
                .get_mut(name)
                .filter(|state| state.generation == generation)
            {
                state.service = Some(service);
                state.tools = tools.clone();
                state.error = None;
                state.reconnect_attempts = 0;
                state.last_reconnect = None;
                true
            } else {
                false
            }
        };
        if !accepted {
            anyhow::bail!("MCP reconnect attempt for '{name}' was superseded");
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
                .filter(|(_, state)| {
                    state.service.is_none()
                        && state.last_reconnect.is_none_or(|last| {
                            last.elapsed().as_secs()
                                >= Self::reconnect_backoff_secs(state.reconnect_attempts)
                        })
                })
                .map(|(n, _)| n.clone())
                .take(MAX_CONCURRENT_MCP_CONNECTIONS)
                .collect()
        };

        let attempts = names.into_iter().map(|name| {
            let manager = self.clone();
            async move {
                let result = manager.reconnect(&name).await;
                (name, result)
            }
        });
        for (name, result) in futures::future::join_all(attempts).await {
            match result {
                Ok(tools) => {
                    tracing::info!("reconnected MCP server '{name}' ({} tools)", tools.len());
                    reconnected.insert(name, tools);
                }
                Err(e) => {
                    tracing::warn!("failed to reconnect MCP server '{name}': {e}");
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
        let service = {
            let mut states = self.states.lock().await;
            let Some(mut state) = states.remove(name) else {
                return Ok(());
            };
            state.service.take()
        };
        if let Some(service) = service {
            cancel_service(name, service).await?;
        }
        Ok(())
    }

    /// Disconnect all servers.
    pub async fn disconnect_all(&self) -> Result<()> {
        let services = {
            let mut states = self.states.lock().await;
            let mut services = Vec::new();
            for (name, mut state) in states.drain() {
                if let Some(service) = state.service.take() {
                    services.push((name, service));
                }
            }
            services
        };
        let cancellations = services
            .into_iter()
            .map(|(name, service)| async move { cancel_service(&name, service).await });
        let mut first_error = None;
        for result in futures::future::join_all(cancellations).await {
            if let Err(error) = result {
                tracing::warn!("{error:#}");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // discover_tools
    // -----------------------------------------------------------------------

    /// Re-discover tools from a connected server and return them.
    pub async fn discover_tools(&self, name: &str) -> Result<Vec<McpToolInfo>> {
        let (peer, generation) = {
            let states = self.states.lock().await;
            let state = states
                .get(name)
                .context(format!("server '{name}' not found"))?;
            let peer = state
                .service
                .as_ref()
                .map(|service| service.peer().clone())
                .context(format!("server '{name}' not connected"))?;
            (peer, state.generation)
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(MCP_REQUEST_TIMEOUT_SECS),
            Self::fetch_tools(&peer, name),
        )
        .await;
        match result {
            Ok(Ok(tools)) => Ok(tools),
            Ok(Err(error)) => {
                self.record_error(name, generation, error.to_string()).await;
                Err(error)
            }
            Err(_) => {
                let error = anyhow::anyhow!("MCP tool discovery timed out for '{name}'");
                self.record_error(name, generation, error.to_string()).await;
                Err(error)
            }
        }
    }

    // -----------------------------------------------------------------------
    // call_tool
    // -----------------------------------------------------------------------

    /// Invoke one tool on a specific connection. The connection identifier is
    /// deliberately kept separate because portable MCP server keys are opaque
    /// and may themselves contain punctuation such as `:`.
    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        args: Value,
    ) -> Result<Value> {
        // Try the call. If it fails with a connection error, mark the server as
        // disconnected so the background reconnection task will pick it up.
        let (peer, generation) = {
            let states = self.states.lock().await;
            let state = states
                .get(server_name)
                .context(format!("server '{server_name}' not found"))?;
            let peer = state
                .service
                .as_ref()
                .map(|service| service.peer().clone())
                .context(format!("server '{server_name}' not connected"))?;
            (peer, state.generation)
        };
        let arguments = args.as_object().cloned().unwrap_or_default();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(MCP_REQUEST_TIMEOUT_SECS),
            peer.call_tool(
                CallToolRequestParams::new(tool_name.to_string()).with_arguments(arguments),
            ),
        )
        .await;
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                let error = anyhow::anyhow!("MCP tool call '{server_name}:{tool_name}' timed out");
                self.record_error(server_name, generation, error.to_string())
                    .await;
                return Err(error);
            }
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
                self.record_error(server_name, generation, msg.clone())
                    .await;
                Err(anyhow::anyhow!(
                    "tool call '{server_name}:{tool_name}' failed (server disconnected): {msg}"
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
    async fn fetch_tools(peer: &Peer<RoleClient>, server_name: &str) -> Result<Vec<McpToolInfo>> {
        let tools = peer
            .list_all_tools()
            .await
            .context(format!("failed to list tools from '{server_name}'"))?;

        let tools = tools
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_command_sets_cwd_and_forces_client_owned_plugin_environment_last() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin");
        let data = temp.path().join("plugin-data");
        let cwd = root.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let data = std::fs::canonicalize(data).unwrap();
        let cwd = std::fs::canonicalize(cwd).unwrap();

        let config = McpStdioConfig {
            command: "portable-server".to_string(),
            args: vec!["--mode".to_string(), "test".to_string()],
            env: HashMap::from([
                ("CUSTOM".to_string(), "configured".to_string()),
                ("PLUGIN_ROOT".to_string(), "attacker-root".to_string()),
                ("PLUGIN_DATA".to_string(), "attacker-data".to_string()),
            ]),
            cwd: Some(cwd.to_string_lossy().to_string()),
            plugin: Some(PluginProcessContext {
                root: root.to_string_lossy().to_string(),
                data: data.to_string_lossy().to_string(),
                cwd_boundary: PluginCwdBoundary::Root,
            }),
        };

        let command = stdio_command(&config).unwrap();
        let command = command.as_std();
        assert_eq!(command.get_program(), "portable-server");
        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            ["--mode", "test"]
        );
        assert_eq!(command.get_current_dir(), Some(cwd.as_path()));

        let environment = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().to_string(),
                    value.map(|value| value.to_string_lossy().to_string()),
                )
            })
            .collect::<HashMap<_, _>>();
        assert_eq!(
            environment.get("CUSTOM"),
            Some(&Some("configured".to_string()))
        );
        assert_eq!(
            environment.get("PLUGIN_ROOT"),
            Some(&Some(root.to_string_lossy().to_string()))
        );
        assert_eq!(
            environment.get("PLUGIN_DATA"),
            Some(&Some(data.to_string_lossy().to_string()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn stdio_command_rejects_plugin_executable_replaced_by_escaping_symlink() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin");
        let data = temp.path().join("plugin-data");
        let executable = root.join("bin/server");
        let outside = temp.path().join("outside-server");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(&executable, "inside").unwrap();
        std::fs::write(&outside, "outside").unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        let canonical_data = std::fs::canonicalize(&data).unwrap();

        let config = McpStdioConfig {
            command: executable.to_string_lossy().to_string(),
            cwd: Some(root.to_string_lossy().to_string()),
            plugin: Some(PluginProcessContext {
                root: canonical_root.to_string_lossy().to_string(),
                data: canonical_data.to_string_lossy().to_string(),
                cwd_boundary: PluginCwdBoundary::Root,
            }),
            ..Default::default()
        };

        std::fs::remove_file(&executable).unwrap();
        symlink(&outside, &executable).unwrap();

        let error = stdio_command(&config).unwrap_err().to_string();
        assert!(error.contains("inside PLUGIN_ROOT"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn stdio_command_rejects_cwd_replaced_across_declared_plugin_boundaries() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin");
        let data = temp.path().join("plugin-data");
        let cwd = root.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        let canonical_data = std::fs::canonicalize(&data).unwrap();
        let original_cwd = std::fs::canonicalize(&cwd).unwrap();

        let config = McpStdioConfig {
            command: "portable-server".to_string(),
            cwd: Some(original_cwd.to_string_lossy().to_string()),
            plugin: Some(PluginProcessContext {
                root: canonical_root.to_string_lossy().to_string(),
                data: canonical_data.to_string_lossy().to_string(),
                cwd_boundary: PluginCwdBoundary::Root,
            }),
            ..Default::default()
        };

        std::fs::remove_dir(&cwd).unwrap();
        symlink(&canonical_data, &cwd).unwrap();

        let error = stdio_command(&config).unwrap_err().to_string();
        assert!(
            error.contains("inside its declared plugin boundary"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stdio_command_rechecks_plugin_data_writability_before_spawn() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin");
        let data = temp.path().join("plugin-data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let data = std::fs::canonicalize(data).unwrap();
        let original_permissions = std::fs::metadata(&data).unwrap().permissions();
        let mut read_only = original_permissions.clone();
        read_only.set_mode(0o555);
        std::fs::set_permissions(&data, read_only).unwrap();
        let preflight = data.join("preflight");
        if let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&preflight)
        {
            drop(file);
            std::fs::remove_file(preflight).unwrap();
            std::fs::set_permissions(&data, original_permissions).unwrap();
            return;
        }

        let config = McpStdioConfig {
            command: "portable-server".to_string(),
            cwd: Some(root.to_string_lossy().to_string()),
            plugin: Some(PluginProcessContext {
                root: root.to_string_lossy().to_string(),
                data: data.to_string_lossy().to_string(),
                cwd_boundary: PluginCwdBoundary::Root,
            }),
            ..Default::default()
        };

        let error = stdio_command(&config).unwrap_err().to_string();
        std::fs::set_permissions(&data, original_permissions).unwrap();

        assert!(error.contains("PLUGIN_DATA is not writable"), "{error}");
    }

    #[tokio::test]
    async fn initial_connection_failure_retains_config_for_reconnect_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let command = temp.path().join("not-installed-yet");
        let cwd = temp.path().to_string_lossy().to_string();
        let config = McpServerConfig::Stdio(McpStdioConfig {
            command: command.to_string_lossy().to_string(),
            args: vec!["--serve".to_string()],
            env: HashMap::from([("CONFIGURED".to_string(), "yes".to_string())]),
            cwd: Some(cwd.clone()),
            plugin: None,
        });
        let manager = McpClientManager::new();

        let initial_error = manager.connect("late-server", &config).await.unwrap_err();
        assert!(initial_error.to_string().contains("failed to spawn"));

        {
            let states = manager.states.lock().await;
            let state = states.get("late-server").expect("failed server retained");
            let McpServerConfig::Stdio(stored) = &state.config else {
                panic!("expected retained stdio configuration");
            };
            assert_eq!(stored.command, command.to_string_lossy());
            assert_eq!(stored.args, ["--serve"]);
            assert_eq!(
                stored.env.get("CONFIGURED").map(String::as_str),
                Some("yes")
            );
            assert_eq!(stored.cwd.as_deref(), Some(cwd.as_str()));
            assert!(state.service.is_none());
            assert!(state.error.is_some());
        }

        let reconnect_error = manager.reconnect("late-server").await.unwrap_err();
        assert!(reconnect_error.to_string().contains("failed to spawn"));
        let statuses = manager.get_statuses().await;
        assert_eq!(statuses.len(), 1);
        assert!(!statuses[0].connected);
        assert!(statuses[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("failed to spawn")));

        manager.disconnect("late-server").await.unwrap();
        assert!(manager.get_statuses().await.is_empty());
        assert!(manager
            .reconnect("late-server")
            .await
            .unwrap_err()
            .to_string()
            .contains("not found"));
    }

    #[tokio::test]
    async fn stale_connection_failure_cannot_clear_a_newer_generation() {
        let manager = McpClientManager::new();
        let retained_tool = McpToolInfo {
            server_name: "server".to_string(),
            tool_name: "current".to_string(),
            qualified_name: "server:current".to_string(),
            description: String::new(),
            input_schema: serde_json::json!({}),
        };
        manager.states.lock().await.insert(
            "server".to_string(),
            ConnectionState {
                generation: 2,
                config: McpServerConfig::Stdio(McpStdioConfig::default()),
                service: None,
                tools: vec![retained_tool],
                error: None,
                reconnect_attempts: 0,
                last_reconnect: None,
            },
        );

        manager
            .record_error("server", 1, "stale failure".to_string())
            .await;

        let states = manager.states.lock().await;
        let state = states.get("server").unwrap();
        assert_eq!(state.generation, 2);
        assert_eq!(state.tools.len(), 1);
        assert!(state.error.is_none());
    }
}
