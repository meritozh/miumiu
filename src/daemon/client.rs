use crate::agent::types::AgentEvent;
use crate::daemon::memory_wire::{
    digest_hex, MemoryOperatorRequestV1, MemoryOperatorResponseV1, MEMORY_API_VERSION_HEADER,
    MEMORY_COLLECTION_ID_HEADER, MEMORY_CONTENT_DIGEST_HEADER, MEMORY_EXPECTED_REVISION_HEADER,
    MEMORY_OBSERVED_AT_HEADER, MEMORY_OPERATION_ID_HEADER, MEMORY_OPERATOR_API_VERSION,
    MEMORY_OPERATOR_CAPABILITY_HEADER, MEMORY_REQUEST_ID_HEADER, MEMORY_SOURCE_RUN_HEADER,
    MEMORY_SOURCE_SESSION_HEADER, MEMORY_SOURCE_STATE_REVISION_HEADER,
};
use crate::daemon::protocol::{
    DaemonBootstrap, DaemonEvent, ModelRouteRequest, RecentLogs, SessionHistoryRequest,
    SessionHistoryResponse, SessionSnapshot, ToolExecuteRequest, ToolExecuteResponse,
    DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER,
};
use crate::memory::paths::RuntimePaths;
use crate::memory::system::{MemoryResponse, OperatorMemoryCommand};
#[cfg(test)]
use crate::tools::types::ToolEffectContract;
use crate::tools::types::ToolOutcome;
use anyhow::Context;
use futures::StreamExt;
use mmdb::native_memory::{
    ArtifactCollectionId, ArtifactSnapshotId, EvidenceId, OperationId, RecordRef,
    MAX_ARTIFACT_SNAPSHOT_BYTES, MAX_EVIDENCE_TEXT_BYTES,
};
use std::collections::HashMap;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

const MAX_OPERATOR_RESPONSE_BYTES: usize = 12 * 1024 * 1024;
const MAX_DAEMON_ERROR_BYTES: usize = 64 * 1024;
const MAX_CONTROL_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SSE_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub struct DaemonClient {
    client: reqwest::Client,
    base_url: String,
    auth_token: Option<String>,
    memory_operator_capability: String,
    active_chat_requests: Arc<Mutex<HashMap<String, String>>>,
}

impl DaemonClient {
    #[cfg(test)]
    pub(crate) fn disconnected_for_test() -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: "test://disconnected".to_string(),
            auth_token: None,
            memory_operator_capability: "test-capability-0000000000000000".to_string(),
            active_chat_requests: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn connect_or_start(paths: &RuntimePaths) -> anyhow::Result<Self> {
        paths.bootstrap_directories()?;
        let config = crate::runtime::config::load_daemon_config(paths)?;
        let status = crate::daemon::service::service_status(paths);
        if !status.running {
            let started = crate::daemon::service::service_start(paths);
            anyhow::ensure!(
                started.started,
                "failed to start required miumiu daemon: {}",
                started
                    .reason
                    .unwrap_or_else(|| "unknown startup failure".to_string())
            );
        }
        anyhow::ensure!(
            poll_health(config.port, 45_000).await,
            "miumiu daemon did not become healthy on port {}",
            config.port
        );
        let memory_operator_capability =
            crate::daemon::memory_wire::read_capability(&paths.memory_operator_capability())?;
        let client = Self {
            client: reqwest::Client::new(),
            base_url: format!("http://127.0.0.1:{}", config.port),
            auth_token: config.auth_token.or_else(|| {
                std::env::var("MIUMIU_DAEMON_TOKEN")
                    .ok()
                    .filter(|token| !token.is_empty())
            }),
            memory_operator_capability,
            active_chat_requests: Arc::new(Mutex::new(HashMap::new())),
        };
        let bootstrap = client.bootstrap().await?;
        anyhow::ensure!(
            bootstrap.api_version == DAEMON_API_VERSION,
            "daemon API version mismatch: client={}, daemon={}",
            DAEMON_API_VERSION,
            bootstrap.api_version
        );
        anyhow::ensure!(
            bootstrap.data_root == paths.root,
            "daemon on port {} owns data root `{}`, expected `{}`",
            config.port,
            bootstrap.data_root,
            paths.root
        );
        Ok(client)
    }

    fn request(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let builder = builder
            .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
            .header(
                MEMORY_OPERATOR_CAPABILITY_HEADER,
                &self.memory_operator_capability,
            );
        match &self.auth_token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }

    async fn decode_json<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> anyhow::Result<T> {
        let status = response.status();
        let bytes = collect_response_bytes(response, MAX_CONTROL_RESPONSE_BYTES).await?;
        if !status.is_success() {
            let message = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
            anyhow::bail!("daemon returned HTTP {status}: {message}");
        }
        serde_json::from_slice(&bytes).context("daemon returned invalid control-plane JSON")
    }

    pub async fn bootstrap(&self) -> anyhow::Result<DaemonBootstrap> {
        let response = self
            .request(self.client.get(format!("{}/v1/bootstrap", self.base_url)))
            .send()
            .await?;
        self.decode_json(response).await
    }

    pub async fn session(&self, session_id: &str) -> anyhow::Result<SessionSnapshot> {
        let response = self
            .request(
                self.client
                    .get(format!("{}/v1/sessions/{session_id}", self.base_url)),
            )
            .send()
            .await?;
        self.decode_json(response).await
    }

    pub async fn clear_session(&self, session_id: &str) -> anyhow::Result<()> {
        let response = self
            .request(
                self.client
                    .post(format!("{}/v1/sessions/{session_id}/clear", self.base_url)),
            )
            .send()
            .await?;
        let _: serde_json::Value = self.decode_json(response).await?;
        Ok(())
    }

    pub async fn update_session_history(
        &self,
        session_id: &str,
        request: &SessionHistoryRequest,
    ) -> anyhow::Result<SessionHistoryResponse> {
        self.post_json(&format!("/v1/sessions/{session_id}/history"), request)
            .await
    }

    pub async fn execute_tool(
        &self,
        operation_id: &str,
        session_id: &str,
        tool: &str,
        input: serde_json::Value,
    ) -> anyhow::Result<ToolExecuteResponse> {
        self.post_json(
            "/v1/tools/execute",
            &ToolExecuteRequest {
                operation_id: operation_id.to_string(),
                session_id: session_id.to_string(),
                tool: tool.to_string(),
                input,
            },
        )
        .await
    }

    pub async fn tool_call(
        &self,
        tool_call_id: &str,
    ) -> anyhow::Result<crate::runtime::store::ToolCallEntry> {
        self.get_json(&format!("/v1/tools/calls/{tool_call_id}"), &[])
            .await
    }

    pub async fn reload(&self) -> anyhow::Result<serde_json::Value> {
        self.post_json("/reload", &serde_json::json!({})).await
    }

    pub async fn workspace_files(&self) -> anyhow::Result<Vec<String>> {
        let response: crate::daemon::protocol::WorkspaceFiles =
            self.get_json("/v1/workspace/files", &[]).await?;
        Ok(response.files)
    }

    pub async fn create_session(&self) -> anyhow::Result<String> {
        let response = self
            .request(self.client.post(format!("{}/chat/new", self.base_url)))
            .send()
            .await?;
        let body: serde_json::Value = self.decode_json(response).await?;
        body.get("sessionId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("daemon session response is missing sessionId"))
    }

    pub async fn chat(&self, session_id: &str, message: &str) -> anyhow::Result<reqwest::Response> {
        self.chat_with_model_input(session_id, message, message)
            .await
    }

    pub async fn chat_with_model_input(
        &self,
        session_id: &str,
        canonical_message: &str,
        model_message: &str,
    ) -> anyhow::Result<reqwest::Response> {
        let response =
            self.request(self.client.post(format!("{}/chat", self.base_url)).json(
                &serde_json::json!({
                    "sessionId": session_id,
                    "message": canonical_message,
                    "canonicalMessage": canonical_message,
                    "modelMessage": model_message,
                }),
            ))
            .send()
            .await?;
        if response.status().is_success() {
            let request_id = response
                .headers()
                .get(DAEMON_REQUEST_ID_HEADER)
                .context("daemon chat response is missing its request id")?
                .to_str()
                .context("daemon chat response request id is invalid")?
                .to_string();
            self.active_chat_requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(session_id.to_string(), request_id);
            Ok(response)
        } else {
            let status = response.status();
            let body = collect_response_bytes(response, MAX_DAEMON_ERROR_BYTES).await?;
            anyhow::bail!(
                "daemon chat failed with HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            )
        }
    }

    pub async fn chat_events(
        &self,
        session_id: &str,
        message: &str,
    ) -> anyhow::Result<tokio::sync::mpsc::Receiver<Result<AgentEvent, String>>> {
        let response = self.chat(session_id, message).await?;
        self.agent_event_receiver(response, session_id.to_string())
    }

    pub async fn chat_events_with_model_input(
        &self,
        session_id: &str,
        canonical_message: &str,
        model_message: &str,
    ) -> anyhow::Result<tokio::sync::mpsc::Receiver<Result<AgentEvent, String>>> {
        let response = self
            .chat_with_model_input(session_id, canonical_message, model_message)
            .await?;
        self.agent_event_receiver(response, session_id.to_string())
    }

    fn agent_event_receiver(
        &self,
        response: reqwest::Response,
        session_id: String,
    ) -> anyhow::Result<tokio::sync::mpsc::Receiver<Result<AgentEvent, String>>> {
        let request_id = response
            .headers()
            .get(DAEMON_REQUEST_ID_HEADER)
            .context("daemon chat response is missing its request id")?
            .to_str()
            .context("daemon chat response request id is invalid")?
            .to_string();
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let client = self.clone();
        tokio::spawn(async move {
            let mut stream = response.bytes_stream();
            let mut buffer = Vec::new();
            let mut terminal = false;
            let mut failure_reported = false;
            'stream: loop {
                let chunk = tokio::select! {
                    _ = tx.closed() => {
                        break;
                    }
                    chunk = stream.next() => chunk,
                };
                let Some(chunk) = chunk else {
                    break;
                };
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        let _ = tx.send(Err(error.to_string())).await;
                        failure_reported = true;
                        break;
                    }
                };
                buffer.extend_from_slice(&chunk);
                while let Some((end, delimiter_len)) = sse_frame_boundary(&buffer) {
                    if end > MAX_SSE_BUFFER_BYTES {
                        let _ = tx
                            .send(Err("daemon SSE frame exceeded the buffer limit".to_string()))
                            .await;
                        failure_reported = true;
                        break 'stream;
                    }
                    let frame = String::from_utf8_lossy(&buffer[..end]).replace("\r\n", "\n");
                    buffer.drain(..end + delimiter_len);
                    let mut event_type = "";
                    let mut data = String::new();
                    for line in frame.lines() {
                        if let Some(value) = line.strip_prefix("event:") {
                            event_type = value.trim();
                        } else if let Some(value) = line.strip_prefix("data:") {
                            if !data.is_empty() {
                                data.push('\n');
                            }
                            data.push_str(value.strip_prefix(' ').unwrap_or(value));
                        }
                    }
                    if event_type.is_empty() || data.is_empty() {
                        continue;
                    }
                    terminal |= matches!(event_type, "done" | "error");
                    match parse_agent_event(event_type, &data) {
                        Ok(event) => {
                            if tx.send(Ok(event)).await.is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = tx.send(Err(error.to_string())).await;
                            failure_reported = true;
                            break 'stream;
                        }
                    }
                }
                if buffer.len() > MAX_SSE_BUFFER_BYTES {
                    let _ = tx
                        .send(Err("daemon SSE frame exceeded the buffer limit".to_string()))
                        .await;
                    failure_reported = true;
                    break;
                }
                if tx.is_closed() {
                    break;
                }
            }
            if !terminal {
                if !failure_reported && !tx.is_closed() {
                    let _ = tx
                        .send(Err(
                            "daemon chat stream ended before a terminal event".to_string()
                        ))
                        .await;
                }
                let _ = client.cancel_chat_request(&session_id, &request_id).await;
            }
            client.clear_chat_request(&session_id, &request_id);
        });
        Ok(rx)
    }

    pub async fn cancel_chat(&self, session_id: &str) -> anyhow::Result<()> {
        #[cfg(test)]
        if self.base_url == "test://disconnected" {
            return Ok(());
        }

        let request_id = self
            .active_chat_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session_id)
            .cloned();
        let Some(request_id) = request_id else {
            return Ok(());
        };
        self.cancel_chat_request(session_id, &request_id).await
    }

    async fn cancel_chat_request(&self, session_id: &str, request_id: &str) -> anyhow::Result<()> {
        let response = self
            .request(
                self.client
                    .post(format!("{}/chat/{session_id}/cancel", self.base_url))
                    .header(DAEMON_REQUEST_ID_HEADER, request_id),
            )
            .send()
            .await?;
        let _: serde_json::Value = self.decode_json(response).await?;
        Ok(())
    }

    fn clear_chat_request(&self, session_id: &str, request_id: &str) {
        let mut active = self
            .active_chat_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if active
            .get(session_id)
            .is_some_and(|active_request_id| active_request_id == request_id)
        {
            active.remove(session_id);
        }
    }

    pub async fn recent_logs(&self, limit: usize) -> anyhow::Result<RecentLogs> {
        let response = self
            .request(
                self.client
                    .get(format!("{}/v1/logs?limit={limit}", self.base_url)),
            )
            .send()
            .await?;
        self.decode_json(response).await
    }

    pub async fn set_chat_route(&self, provider: &str, model: &str) -> anyhow::Result<()> {
        let response = self
            .request(
                self.client
                    .post(format!("{}/v1/models/chat-route", self.base_url))
                    .json(&ModelRouteRequest {
                        provider: provider.to_string(),
                        model: model.to_string(),
                    }),
            )
            .send()
            .await?;
        let _: serde_json::Value = self.decode_json(response).await?;
        Ok(())
    }

    pub async fn execute_memory(
        &self,
        command: &OperatorMemoryCommand,
    ) -> anyhow::Result<MemoryResponse> {
        let port = self
            .base_url
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid daemon base URL"))?;
        post_memory_operator(
            port,
            self.auth_token.as_deref(),
            &self.memory_operator_capability,
            command,
        )
        .await
    }

    pub async fn events(&self, session_id: &str) -> anyhow::Result<reqwest::Response> {
        let response = self
            .request(
                self.client
                    .get(format!("{}/v1/events", self.base_url))
                    .query(&[("sessionId", session_id)]),
            )
            .send()
            .await?;
        if response.status().is_success() {
            Ok(response)
        } else {
            let status = response.status();
            anyhow::bail!("daemon event stream failed with HTTP {status}")
        }
    }

    pub fn parse_runtime_event(data: &str) -> anyhow::Result<DaemonEvent> {
        serde_json::from_str(data).context("daemon returned an invalid runtime event")
    }

    pub async fn runtime_events(
        &self,
        session_id: &str,
    ) -> anyhow::Result<tokio::sync::mpsc::Receiver<Result<DaemonEvent, String>>> {
        let response = self.events(session_id).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        tokio::spawn(async move {
            let mut stream = response.bytes_stream();
            let mut buffer = Vec::new();
            loop {
                let chunk = tokio::select! {
                    _ = tx.closed() => return,
                    chunk = stream.next() => chunk,
                };
                let Some(chunk) = chunk else {
                    return;
                };
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        let _ = tx.send(Err(error.to_string())).await;
                        return;
                    }
                };
                buffer.extend_from_slice(&chunk);
                while let Some((end, delimiter_len)) = sse_frame_boundary(&buffer) {
                    if end > MAX_SSE_BUFFER_BYTES {
                        let _ = tx
                            .send(Err(
                                "daemon event frame exceeded the buffer limit".to_string()
                            ))
                            .await;
                        return;
                    }
                    let frame = String::from_utf8_lossy(&buffer[..end]).replace("\r\n", "\n");
                    buffer.drain(..end + delimiter_len);
                    let data = frame
                        .lines()
                        .filter_map(|line| line.strip_prefix("data:"))
                        .map(|value| value.strip_prefix(' ').unwrap_or(value))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if data.is_empty() {
                        continue;
                    }
                    let event = Self::parse_runtime_event(&data).map_err(|error| error.to_string());
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
                if buffer.len() > MAX_SSE_BUFFER_BYTES {
                    let _ = tx
                        .send(Err(
                            "daemon event frame exceeded the buffer limit".to_string()
                        ))
                        .await;
                    return;
                }
            }
        });
        Ok(rx)
    }

    pub async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> anyhow::Result<T> {
        let response = self
            .request(
                self.client
                    .get(format!("{}{}", self.base_url, path))
                    .query(query),
            )
            .send()
            .await?;
        self.decode_json(response).await
    }

    pub async fn post_json<T, B>(&self, path: &str, body: &B) -> anyhow::Result<T>
    where
        T: serde::de::DeserializeOwned,
        B: serde::Serialize + ?Sized,
    {
        let response = self
            .request(
                self.client
                    .post(format!("{}{}", self.base_url, path))
                    .json(body),
            )
            .send()
            .await?;
        self.decode_json(response).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDownloadReceipt {
    pub byte_len: u64,
    pub content_digest: String,
    pub media_type: String,
    pub source_session_id: Option<String>,
    pub source_run_id: Option<String>,
    pub source_state_revision: Option<u64>,
}

pub async fn parse_sse(body: &[u8]) -> anyhow::Result<Vec<AgentEvent>> {
    anyhow::ensure!(
        body.len() <= MAX_SSE_BUFFER_BYTES,
        "daemon SSE response exceeded the buffer limit"
    );
    let mut buffer = body.to_vec();
    let mut events = Vec::new();
    while let Some((end, delimiter_len)) = sse_frame_boundary(&buffer) {
        let frame = String::from_utf8_lossy(&buffer[..end]).replace("\r\n", "\n");
        buffer.drain(..end + delimiter_len);
        let mut event_type = "";
        let mut data = String::new();
        for line in frame.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event_type = value.trim();
            } else if let Some(value) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
            }
        }
        if !event_type.is_empty() && !data.is_empty() {
            events.push(parse_agent_event(event_type, &data)?);
        }
    }
    Ok(events)
}

fn sse_frame_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|end| (end, 2))
        .or_else(|| {
            buffer
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|end| (end, 4))
        })
}

pub fn parse_agent_event(event_type: &str, data: &str) -> anyhow::Result<AgentEvent> {
    let event = match event_type {
        "text_delta" => AgentEvent::TextDelta {
            delta: data.to_string(),
        },
        "reasoning" => AgentEvent::Reasoning {
            delta: data.to_string(),
        },
        "turn_start" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct TurnStartData {
                turn: usize,
            }
            let parsed: TurnStartData =
                serde_json::from_str(data).context("invalid turn_start event")?;
            AgentEvent::TurnStart { turn: parsed.turn }
        }
        "progress" => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct ProgressData {
                epoch: u64,
                model_iterations: u64,
                compacted_messages: u64,
                usage: crate::agent::types::TokenUsage,
            }
            let parsed: ProgressData =
                serde_json::from_str(data).context("invalid progress event")?;
            AgentEvent::Progress {
                epoch: parsed.epoch,
                model_iterations: parsed.model_iterations,
                compacted_messages: parsed.compacted_messages,
                usage: parsed.usage,
            }
        }
        "tool_start" => {
            #[derive(serde::Deserialize)]
            struct ToolStartData {
                tool_name: String,
                tool_call_id: String,
                arguments: serde_json::Value,
                effect_contract: crate::tools::types::ToolEffectContract,
            }
            let parsed: ToolStartData =
                serde_json::from_str(data).context("invalid tool_start event")?;
            AgentEvent::ToolStart {
                tool_name: parsed.tool_name,
                tool_call_id: parsed.tool_call_id,
                arguments: parsed.arguments,
                effect_contract: parsed.effect_contract,
                memory_exposure: crate::tools::types::MemoryExposureContract::none(),
            }
        }
        "tool_end" => {
            #[derive(serde::Deserialize)]
            struct ToolEndData {
                tool_name: String,
                tool_call_id: String,
                result: String,
                outcome: ToolOutcome,
                error: Option<String>,
            }
            let parsed: ToolEndData =
                serde_json::from_str(data).context("invalid tool_end event")?;
            AgentEvent::ToolEnd {
                tool_name: parsed.tool_name,
                tool_call_id: parsed.tool_call_id,
                result: parsed.result,
                success: parsed.outcome.is_success(),
                outcome: parsed.outcome,
                error: parsed.error,
            }
        }
        "done" => AgentEvent::Done {
            stop_reason: crate::llm::types::StopReason::from_anthropic(data),
            usage: Default::default(),
        },
        "error" => AgentEvent::Error {
            message: data.to_string(),
        },
        _ => anyhow::bail!("daemon returned unsupported SSE event `{event_type}`"),
    };
    Ok(event)
}

pub async fn poll_health(port: u16, timeout_ms: u64) -> bool {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/health");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if let Ok(Ok(response)) = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            client.get(&url).send(),
        )
        .await
        {
            if response.status().is_success() {
                return true;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

pub async fn post_new_session(port: u16, local_capability: &str) -> anyhow::Result<String> {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/chat/new");
    let resp = client
        .post(&url)
        .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
        .header(MEMORY_OPERATOR_CAPABILITY_HEADER, local_capability)
        .send()
        .await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await?;
    if !status.is_success() {
        anyhow::bail!("failed to create session: {body}");
    }
    body["sessionId"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow::anyhow!("session response missing sessionId"))
}

pub async fn post_chat_turn(
    port: u16,
    local_capability: &str,
    session_id: &str,
    message: &str,
) -> anyhow::Result<reqwest::Response> {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/chat");
    let resp = client
        .post(&url)
        .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
        .header(MEMORY_OPERATOR_CAPABILITY_HEADER, local_capability)
        .json(&serde_json::json!({ "sessionId": session_id, "message": message }))
        .send()
        .await?;
    Ok(resp)
}

pub async fn post_memory_operator(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    command: &OperatorMemoryCommand,
) -> anyhow::Result<MemoryResponse> {
    let wire = MemoryOperatorRequestV1::from_application(command)?;
    let request_id = wire.request_id.clone();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/memory/operator");
    let request = authenticated(
        client.post(&url).json(&wire),
        auth_token,
        memory_operator_capability,
    );
    let response = request.send().await?;
    let status = response.status();
    let response: MemoryOperatorResponseV1 =
        collect_json_response(response, MAX_OPERATOR_RESPONSE_BYTES).await?;
    anyhow::ensure!(
        response.request_id == request_id,
        "memory operator response request id mismatch"
    );
    if !status.is_success() && response.ok {
        anyhow::bail!("daemon returned HTTP {status} with a successful response body");
    }
    response.into_application()
}

#[allow(clippy::too_many_arguments)]
pub async fn post_artifact_snapshot(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    operation_id: OperationId,
    collection_id: ArtifactCollectionId,
    expected_collection_revision: u64,
    observed_at_ms: i64,
    media_type: &str,
    file_path: &Path,
) -> anyhow::Result<MemoryResponse> {
    let file =
        open_bounded_regular_file(file_path, MAX_ARTIFACT_SNAPSHOT_BYTES, "artifact snapshot")?;
    let byte_len = file.metadata()?.len();
    let file = tokio::fs::File::from_std(file);
    let request_id = uuid::Uuid::new_v4().to_string();
    let url = format!("http://127.0.0.1:{port}/memory/artifacts/snapshots");
    let request = reqwest::Client::new()
        .post(url)
        .header(MEMORY_API_VERSION_HEADER, MEMORY_OPERATOR_API_VERSION)
        .header(MEMORY_REQUEST_ID_HEADER, &request_id)
        .header(MEMORY_OPERATION_ID_HEADER, operation_id.to_string())
        .header(
            MEMORY_COLLECTION_ID_HEADER,
            crate::runtime::memory_record::record_ref_label(RecordRef::ArtifactCollection(
                collection_id,
            )),
        )
        .header(
            MEMORY_EXPECTED_REVISION_HEADER,
            expected_collection_revision.to_string(),
        )
        .header(MEMORY_OBSERVED_AT_HEADER, observed_at_ms.to_string())
        .header(reqwest::header::CONTENT_TYPE, media_type)
        .header(reqwest::header::CONTENT_LENGTH, byte_len)
        .body(reqwest::Body::wrap_stream(ReaderStream::new(file)));
    let response = authenticated(request, auth_token, memory_operator_capability)
        .send()
        .await?;
    let status = response.status();
    let response: MemoryOperatorResponseV1 =
        collect_json_response(response, MAX_OPERATOR_RESPONSE_BYTES).await?;
    anyhow::ensure!(
        response.request_id == request_id,
        "artifact import response request id mismatch"
    );
    if !status.is_success() && response.ok {
        anyhow::bail!("daemon returned HTTP {status} with a successful response body");
    }
    response.into_application()
}

pub async fn download_artifact_snapshot(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    snapshot_id: ArtifactSnapshotId,
    output: &Path,
) -> anyhow::Result<MemoryDownloadReceipt> {
    let url = format!("http://127.0.0.1:{port}/memory/artifacts/snapshots/{snapshot_id}/content");
    let response = authenticated(
        reqwest::Client::new().get(url),
        auth_token,
        memory_operator_capability,
    )
    .send()
    .await?;
    stream_verified_download(response, output, MAX_ARTIFACT_SNAPSHOT_BYTES).await
}

pub async fn download_evidence_source(
    port: u16,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
    evidence_id: EvidenceId,
    output: &Path,
) -> anyhow::Result<MemoryDownloadReceipt> {
    let url = format!("http://127.0.0.1:{port}/memory/evidence/{evidence_id}/source");
    let response = authenticated(
        reqwest::Client::new().get(url),
        auth_token,
        memory_operator_capability,
    )
    .send()
    .await?;
    stream_verified_download(response, output, MAX_EVIDENCE_TEXT_BYTES).await
}

fn authenticated(
    mut request: reqwest::RequestBuilder,
    auth_token: Option<&str>,
    memory_operator_capability: &str,
) -> reqwest::RequestBuilder {
    request = request.header(
        MEMORY_OPERATOR_CAPABILITY_HEADER,
        memory_operator_capability,
    );
    if let Some(token) = auth_token {
        request = request.bearer_auth(token);
    }
    request
}

async fn collect_json_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<T> {
    let bytes = collect_response_bytes(response, max_bytes).await?;
    serde_json::from_slice(&bytes).context("daemon returned invalid versioned memory JSON")
}

async fn collect_response_bytes(
    response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        anyhow::bail!("daemon response exceeds {max_bytes} bytes");
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= max_bytes,
            "daemon response exceeds {max_bytes} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn stream_verified_download(
    response: reqwest::Response,
    output: &Path,
    max_bytes: usize,
) -> anyhow::Result<MemoryDownloadReceipt> {
    let status = response.status();
    if !status.is_success() {
        let error = String::from_utf8_lossy(
            &collect_response_bytes(response, MAX_DAEMON_ERROR_BYTES).await?,
        )
        .into_owned();
        anyhow::bail!("memory download failed with HTTP {status}: {error}");
    }
    let headers = response.headers();
    anyhow::ensure!(
        header_value(headers, MEMORY_API_VERSION_HEADER)? == MEMORY_OPERATOR_API_VERSION,
        "unsupported memory download API version"
    );
    let byte_len = header_value(headers, reqwest::header::CONTENT_LENGTH.as_str())?
        .parse::<u64>()
        .context("invalid memory download content length")?;
    anyhow::ensure!(
        byte_len > 0 && byte_len <= max_bytes as u64,
        "memory download length exceeds its route limit"
    );
    let expected_digest = header_value(headers, MEMORY_CONTENT_DIGEST_HEADER)?.to_string();
    anyhow::ensure!(
        expected_digest.len() == 64 && expected_digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid memory download digest"
    );
    let media_type = header_value(headers, reqwest::header::CONTENT_TYPE.as_str())?.to_string();
    let source_session_id = optional_header(headers, MEMORY_SOURCE_SESSION_HEADER)?;
    let source_run_id = optional_header(headers, MEMORY_SOURCE_RUN_HEADER)?;
    let source_state_revision = optional_header(headers, MEMORY_SOURCE_STATE_REVISION_HEADER)?
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("invalid canonical source state revision")?;

    let (staging, file) = create_secure_staging_file(output)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut hasher = blake3::Hasher::new();
    let mut observed = 0_u64;
    let mut stream = response.bytes_stream();
    let transfer = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            observed = observed
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| anyhow::anyhow!("memory download length overflow"))?;
            anyhow::ensure!(
                observed <= byte_len && observed <= max_bytes as u64,
                "memory download exceeded its declared length"
            );
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        anyhow::ensure!(observed == byte_len, "memory download was truncated");
        anyhow::ensure!(
            digest_hex(hasher.finalize().as_bytes()) == expected_digest.to_ascii_lowercase(),
            "memory download digest mismatch"
        );
        file.sync_all().await?;
        anyhow::Ok(())
    }
    .await;
    drop(file);
    if let Err(error) = transfer {
        let _ = std::fs::remove_file(&staging);
        return Err(error);
    }
    install_staging_file(&staging, output)?;
    Ok(MemoryDownloadReceipt {
        byte_len,
        content_digest: expected_digest,
        media_type,
        source_session_id,
        source_run_id,
        source_state_revision,
    })
}

fn open_bounded_regular_file(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("cannot open {label} file `{}`", path.display()))?;
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_file(), "{label} path is not a regular file");
    anyhow::ensure!(
        metadata.len() > 0 && metadata.len() <= max_bytes as u64,
        "{label} file has an invalid length"
    );
    Ok(file)
}

fn create_secure_staging_file(
    output: &Path,
) -> anyhow::Result<(std::path::PathBuf, std::fs::File)> {
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = output
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("export path must name a file"))?;
    let staging = parent.join(format!(
        ".{}.miumiu-{}.tmp",
        file_name.to_string_lossy(),
        ulid::Ulid::new()
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&staging)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok((staging, file))
}

fn install_staging_file(staging: &Path, output: &Path) -> anyhow::Result<()> {
    if let Err(error) = std::fs::hard_link(staging, output) {
        let _ = std::fs::remove_file(staging);
        return Err(error)
            .with_context(|| format!("refusing to overwrite export path `{}`", output.display()));
    }
    std::fs::remove_file(staging)?;
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn header_value<'a>(
    headers: &'a reqwest::header::HeaderMap,
    name: &str,
) -> anyhow::Result<&'a str> {
    headers
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("memory download is missing header `{name}`"))?
        .to_str()
        .with_context(|| format!("memory download header `{name}` is invalid"))
}

fn optional_header(
    headers: &reqwest::header::HeaderMap,
    name: &str,
) -> anyhow::Result<Option<String>> {
    headers
        .get(name)
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .with_context(|| format!("memory download header `{name}` is invalid"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sse_parser_preserves_text_whitespace_and_decodes_progress() {
        let events = parse_sse(
            b"event: text_delta\ndata:  hello \n\nevent: turn_start\ndata: {\"turn\":2}\n\nevent: progress\ndata: {\"epoch\":3,\"modelIterations\":4,\"compactedMessages\":5,\"usage\":{\"input_tokens\":6,\"output_tokens\":7,\"total_tokens\":13}}\n\n",
        )
        .await
        .unwrap();

        assert!(matches!(
            &events[0],
            AgentEvent::TextDelta { delta } if delta == " hello "
        ));
        assert!(matches!(&events[1], AgentEvent::TurnStart { turn: 2 }));
        assert!(matches!(
            &events[2],
            AgentEvent::Progress {
                epoch: 3,
                model_iterations: 4,
                compacted_messages: 5,
                usage,
            } if usage.total_tokens == 13
        ));
    }

    #[test]
    fn tool_sse_round_trip_preserves_contract_and_treats_outcome_as_truth() {
        let start = parse_agent_event(
            "tool_start",
            r#"{"tool_name":"write","tool_call_id":"call-1","arguments":{},"effect_contract":{"effectClass":"idempotentWrite","supportsIdempotencyKey":true,"supportsReconciliation":false,"supportsCompensation":false}}"#,
        )
        .unwrap();
        assert!(matches!(
            start,
            AgentEvent::ToolStart {
                effect_contract,
                ..
            } if effect_contract
                == ToolEffectContract::idempotent_write().with_idempotency_key_support()
        ));

        let end = parse_agent_event(
            "tool_end",
            r#"{"tool_name":"write","tool_call_id":"call-1","result":"failed","success":true,"outcome":"effectUnknown","error":"timeout"}"#,
        )
        .unwrap();
        assert!(matches!(
            end,
            AgentEvent::ToolEnd {
                success: false,
                outcome: ToolOutcome::EffectUnknown,
                ..
            }
        ));
    }
}
