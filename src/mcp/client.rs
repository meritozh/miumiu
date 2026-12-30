use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::model::{CallToolRequestParams, ClientJsonRpcMessage};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{Peer, RoleClient, ServiceExt};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

pub use miumiu_core::mcp::*;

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
pub(crate) struct BoundedMcpHttpClient {
    request_client: reqwest::Client,
    stream_client: reqwest::Client,
}

impl BoundedMcpHttpClient {
    pub(crate) fn new(builder: impl Fn() -> reqwest::ClientBuilder) -> Result<Self> {
        let base_client = || {
            builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(
                    MCP_HTTP_CONNECT_TIMEOUT_SECS,
                ))
        };
        Ok(Self {
            request_client: base_client()
                .timeout(std::time::Duration::from_secs(MCP_REQUEST_TIMEOUT_SECS))
                .build()
                .context("failed to build bounded MCP request client")?,
            stream_client: base_client()
                .build()
                .context("failed to build redirect-safe MCP streaming client")?,
        })
    }
}

impl StreamableHttpClient for BoundedMcpHttpClient {
    type Error = reqwest::Error;

    // Every method forwards, including the ones rmcp gives a default body:
    // reqwest's own implementation of the size-limited variants enforces the
    // SSE event and response-body limits, and a default body would drop them.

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

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> std::result::Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.request_client
            .post_message_with_max_sse_event_size(
                uri,
                message,
                session_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> std::result::Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.request_client
            .post_message_with_response_limits(
                uri,
                message,
                session_id,
                auth_header,
                custom_headers,
                limits,
            )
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
        session_id: Option<Arc<str>>,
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

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> std::result::Result<
        BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        self.stream_client
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

/// The child gets only the configured environment, never the daemon's.
fn stdio_command(config: &McpStdioConfig) -> Command {
    let mut command = Command::new(&config.command);
    command.args(&config.args).env_clear().envs(&config.env);
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    command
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
        self.connect_generation(name, config, generation, previous_service, "connection")
            .await
            .map(|_| ())
    }

    async fn connect_generation(
        &self,
        name: &str,
        config: &McpServerConfig,
        generation: u64,
        stale_service: Option<rmcp::service::RunningService<RoleClient, ()>>,
        verb: &str,
    ) -> Result<Vec<McpToolInfo>> {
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
                let service = Self::spawn_service(name, config).await?;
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
                    "MCP server '{name}' did not finish {verb} within {MCP_CONNECT_TIMEOUT_SECS}s"
                );
                self.record_error(name, generation, error.to_string()).await;
                return Err(error);
            }
        };

        let mut states = self.states.lock().await;
        let Some(state) = states
            .get_mut(name)
            .filter(|state| state.generation == generation)
        else {
            anyhow::bail!("MCP {verb} attempt for '{name}' was superseded");
        };
        state.service = Some(service);
        state.tools = tools.clone();
        state.error = None;
        state.reconnect_attempts = 0;
        state.last_reconnect = None;
        Ok(tools)
    }

    /// Spawn a new MCP service from one configured server.
    async fn spawn_service(
        name: &str,
        config: &McpServerConfig,
    ) -> Result<rmcp::service::RunningService<RoleClient, ()>> {
        match config {
            McpServerConfig::Stdio(config) => {
                let cmd = stdio_command(config);
                let transport = TokioChildProcess::new(cmd)
                    .context(format!("failed to spawn MCP server '{name}'"))?;
                ().serve(transport)
                    .await
                    .context(format!("failed to connect to MCP server '{name}'"))
            }
            McpServerConfig::StreamableHttp(config) => {
                let client = BoundedMcpHttpClient::new(reqwest::Client::builder)?;
                let mut headers = HashMap::new();
                for (name, value) in &config.headers {
                    headers.insert(
                        reqwest::header::HeaderName::from_bytes(name.as_bytes())?,
                        reqwest::header::HeaderValue::from_str(value)?,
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
        self.connect_generation(name, &config, generation, stale_service, "reconnect")
            .await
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

    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        args: Value,
    ) -> Result<Value> {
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
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(MCP_REQUEST_TIMEOUT_SECS),
            peer.call_tool(
                CallToolRequestParams::new(tool_name.to_string()).with_arguments(arguments),
            ),
        )
        .await;
        match outcome {
            Ok(Ok(result)) => Ok(serde_json::to_value(&result)?),
            Ok(Err(error)) => {
                let msg = error.to_string();
                self.record_error(server_name, generation, msg.clone()).await;
                anyhow::bail!("tool call '{server_name}:{tool_name}' failed (server disconnected): {msg}");
            }
            Err(_) => {
                let error = anyhow::anyhow!("MCP tool call '{server_name}:{tool_name}' timed out");
                self.record_error(server_name, generation, error.to_string()).await;
                Err(error)
            }
        }
    }

    // -----------------------------------------------------------------------
    // helpers
    // -----------------------------------------------------------------------

    /// Read connectivity and qualified names together without copying server
    /// configuration, error messages or tool schemas into the session view.
    pub async fn inventory(&self) -> Vec<(String, bool, Vec<String>)> {
        let mut servers: Vec<_> = self.states.lock().await.iter()
            .map(|(server, state)| {
                let names: Vec<_> = state.tools.iter().map(|t| t.qualified_name.clone()).collect();
                (server.clone(), state.service.is_some(), names)
            })
            .collect();
        servers.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, _, names) in &mut servers {
            names.sort();
        }
        servers
    }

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
                let qualified_name =
                    crate::tools::registry::extension_tool_name("mcp", &[server_name, &t.name]);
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
pub(crate) mod testing {
    use super::*;

    type Seen = Arc<std::sync::Mutex<Vec<Option<String>>>>;

    pub(crate) struct EchoServer {
        pub url: String,
        pub seen: Seen,
        server: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl Drop for EchoServer {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// A stateless streamable HTTP MCP server on loopback: JSON responses that
    /// echo the request id, 202 for notifications, and no session, so the
    /// client opens no standalone SSE stream.
    pub(crate) async fn echo_server() -> EchoServer {
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::{IntoResponse, Response};

        async fn handle(
            axum::extract::State(seen): axum::extract::State<Seen>,
            headers: HeaderMap,
            axum::Json(message): axum::Json<Value>,
        ) -> Response {
            let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(str::to_owned);
            seen.lock().unwrap().push(auth);
            let Some(id) = message.get("id").cloned() else {
                return StatusCode::ACCEPTED.into_response();
            };
            let result = match message["method"].as_str() {
                Some("initialize") => serde_json::json!({
                    "protocolVersion": message["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "loopback", "version": "0" },
                }),
                Some("tools/list") => serde_json::json!({
                    "tools": [{ "name": "echo", "description": "Echo", "inputSchema": { "type": "object" } }],
                }),
                Some("tools/call") if message["params"]["name"] == "echo" => serde_json::json!({
                    "content": [{ "type": "text", "text": message["params"]["arguments"]["text"] }],
                }),
                _ => return StatusCode::BAD_REQUEST.into_response(),
            };
            axum::Json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
        }

        let seen = Seen::default();
        let app = axum::Router::new()
            .route("/mcp", axum::routing::post(handle))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        EchoServer { url, seen, server }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streamable_http_server_connects_with_configured_headers() {
        let server = testing::echo_server().await;
        let manager = McpClientManager::new();
        let config = McpServerConfig::StreamableHttp(McpHttpConfig {
            url: server.url.clone(),
            headers: HashMap::from([("Authorization".into(), "Bearer loopback".into())]),
        });
        manager.connect("remote", &config).await.unwrap();
        let tools = manager.list_tools().await;
        assert_eq!(tools.iter().map(|t| t.qualified_name.as_str()).collect::<Vec<_>>(), ["mcp__remote__echo"]);
        assert!(manager.get_statuses().await.iter().all(|s| s.connected));
        manager.disconnect("remote").await.unwrap();

        // initialize, the initialized notification, and tools/list all carry the header.
        let seen = server.seen.lock().unwrap();
        assert!(seen.len() >= 3 && seen.iter().all(|auth| auth.as_deref() == Some("Bearer loopback")), "{seen:?}");
    }

    #[tokio::test]
    async fn connection_failure_retains_config_and_generation_guards_stale_errors() {
        let temp = tempfile::tempdir().unwrap();
        let command = temp.path().join("not-installed-yet");
        let config = McpServerConfig::Stdio(McpStdioConfig {
            command: command.to_string_lossy().into_owned(),
            args: vec!["--serve".into()],
            env: HashMap::from([("CONFIGURED".into(), "yes".into())]),
            cwd: Some(temp.path().to_string_lossy().into_owned()),
        });
        let manager = McpClientManager::new();
        assert!(manager.connect("late-server", &config).await.unwrap_err().to_string().contains("failed to spawn"));
        assert!(manager.reconnect("late-server").await.unwrap_err().to_string().contains("failed to spawn"));
        let statuses = manager.get_statuses().await;
        assert_eq!(statuses.len(), 1);
        assert!(!statuses[0].connected && statuses[0].error.as_deref().is_some_and(|e| e.contains("failed to spawn")));
        manager.disconnect("late-server").await.unwrap();
        assert!(manager.get_statuses().await.is_empty());
        assert!(manager.reconnect("late-server").await.unwrap_err().to_string().contains("not found"));

        manager.states.lock().await.insert("server".into(), ConnectionState {
            generation: 2, config: McpServerConfig::Stdio(McpStdioConfig::default()),
            service: None, tools: vec![McpToolInfo { server_name: "server".into(), tool_name: "current".into(), qualified_name: "mcp__server__current".into(), description: String::new(), input_schema: serde_json::json!({}) }],
            error: None, reconnect_attempts: 0, last_reconnect: None,
        });
        manager.record_error("server", 1, "stale failure".into()).await;
        let states = manager.states.lock().await;
        let state = states.get("server").unwrap();
        assert_eq!((state.generation, state.tools.len(), state.error.is_none()), (2, 1, true));
    }
}
