use crate::agent::types::AgentEvent;
use crate::daemon::protocol::{
    path_segment, read_capability, DaemonBootstrap, DaemonEvent, SessionSnapshot, DAEMON_API_VERSION,
    DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER, MEMORY_CONTENT_DIGEST_HEADER,
    MEMORY_OPERATOR_CAPABILITY_HEADER, MEMORY_SOURCE_RUN_HEADER, MEMORY_SOURCE_SESSION_HEADER,
    MEMORY_SOURCE_STATE_REVISION_HEADER,
};
use crate::memory::paths::RuntimePaths;
use crate::memory::system::{MemoryResponse, OperatorMemoryCommand};
use crate::runtime::conversation::AttachmentRef;
#[cfg(test)]
use crate::tools::types::ToolEffectContract;
use crate::tools::types::ToolOutcome;
use anyhow::Context;
use futures::StreamExt;
use miumiu_contracts::daemon::{
    sse_fields, verify_daemon_identity_proof, SseDecoder, DAEMON_HEALTH_NONCE_HEADER,
    DAEMON_IDENTITY_PROOF_HEADER, DAEMON_MAX_HEALTH_BODY_BYTES,
};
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

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSubmission {
    #[serde(default)]
    pub input_kind: crate::harness::inbox::InputKind,
    pub message_id: String,
    #[serde(
        default,
        skip_serializing_if = "crate::harness::HarnessSelection::is_default"
    )]
    pub harness: crate::harness::HarnessSelection,
    pub canonical_message: String,
    pub model_message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

impl ChatSubmission {
    pub fn new(canonical_message: String, model_message: String) -> Self {
        Self {
            message_id: uuid::Uuid::new_v4().to_string(),
            input_kind: Default::default(),
            harness: Default::default(),
            canonical_message,
            model_message,
            attachments: Vec::new(),
        }
    }
}

pub enum ChatResponse {
    Stream {
        request_id: String,
        events: OwnedAgentEvents,
    },
    Existing(crate::daemon::protocol::ChatReplayReceipt),
}

pub struct OwnedEvents<T> {
    receiver: Option<tokio::sync::mpsc::Receiver<Result<T, String>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl<T> OwnedEvents<T> {
    pub async fn recv(&mut self) -> Option<Result<T, String>> {
        self.receiver.as_mut()?.recv().await
    }

    #[cfg(test)]
    pub async fn shutdown(mut self) {
        self.receiver.take();
        if let Some(mut task) = self.task.take() {
            if tokio::time::timeout(std::time::Duration::from_secs(3), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl<T> Drop for OwnedEvents<T> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub type OwnedAgentEvents = OwnedEvents<AgentEvent>;
pub type OwnedRuntimeEvents = OwnedEvents<DaemonEvent>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDownloadReceipt {
    pub byte_len: u64,
    pub content_digest: String,
    pub media_type: String,
    pub source_session_id: Option<String>,
    pub source_run_id: Option<String>,
    pub source_state_revision: Option<u64>,
}

enum SseAction<T> {
    Skip,
    Emit(T, bool),
    Error { message: String, stop: bool },
}

fn spawn_sse_connection<T: Send + 'static>(
    response: reqwest::Response,
    mut handle_frame: impl FnMut(&str, Option<&str>) -> SseAction<T> + Send + 'static,
    eof_error: Option<&'static str>,
    on_close: impl FnOnce() + Send + 'static,
) -> OwnedEvents<T> {
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    let task = tokio::spawn(async move {
        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut terminal = false;
        let mut failure_reported = false;
        'stream: while let Some(chunk) = tokio::select! {
            _ = tx.closed() => None,
            chunk = stream.next() => chunk,
        } {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    let _ = tx.send(Err(error.to_string())).await;
                    failure_reported = true;
                    break;
                }
            };
            for byte in chunk {
                let frame = match decoder.push(byte) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => continue,
                    Err(error) => {
                        let _ = tx.send(Err(error.to_string())).await;
                        failure_reported = true;
                        break 'stream;
                    }
                };
                let (event_type, data) = sse_fields(&frame);
                match handle_frame(event_type, data.as_deref()) {
                    SseAction::Skip => {}
                    SseAction::Emit(event, is_terminal) => {
                        terminal |= is_terminal;
                        if tx.send(Ok(event)).await.is_err() {
                            break 'stream;
                        }
                    }
                    SseAction::Error { message, stop } => {
                        let _ = tx.send(Err(message)).await;
                        if stop {
                            failure_reported = true;
                            break 'stream;
                        }
                    }
                }
            }
            if tx.is_closed() {
                break;
            }
        }
        if let Some(message) = eof_error {
            if !terminal && !failure_reported && !tx.is_closed() {
                let _ = tx.send(Err(message.to_string())).await;
            }
        }
        on_close();
    });
    OwnedEvents {
        receiver: Some(rx),
        task: Some(task),
    }
}

#[derive(Clone)]
pub struct DaemonClient {
    client: reqwest::Client,
    base_url: String,
    auth_token: Option<String>,
    memory_operator_capability: String,
    active_chat_requests: Arc<Mutex<HashMap<String, String>>>,
}

fn build_daemon_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("daemon HTTP client")
}

async fn verify_daemon_health_identity(
    http: &reqwest::Client,
    port: u16,
    paths: &RuntimePaths,
) -> anyhow::Result<String> {
    let url = format!("http://127.0.0.1:{port}/health");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
    loop {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        match tokio::time::timeout(
            std::time::Duration::from_secs(2),
            http.get(&url)
                .header(DAEMON_HEALTH_NONCE_HEADER, &nonce)
                .send(),
        )
        .await
        {
            Ok(Ok(response)) => {
                anyhow::ensure!(
                    response.status() == reqwest::StatusCode::OK,
                    "refusing to connect to listener on 127.0.0.1:{port}: /health returned HTTP {}",
                    response.status().as_u16()
                );
                let proof = response
                    .headers()
                    .get(DAEMON_IDENTITY_PROOF_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let _health_body =
                    collect_response_bytes(response, DAEMON_MAX_HEALTH_BODY_BYTES)
                        .await
                        .context("failed to read daemon /health payload")?;
                let capability = read_capability(&paths.memory_operator_capability()).ok();
                let proof_valid = capability.as_deref().is_some_and(|cap| {
                    verify_daemon_identity_proof(cap, DAEMON_API_VERSION, &paths.root, &nonce, &proof)
                });
                anyhow::ensure!(
                    proof_valid,
                    "refusing to connect to unverified listener on 127.0.0.1:{port}: daemon identity proof missing or invalid"
                );
                return Ok(capability.expect("proof_valid implies capability"));
            }
            Ok(Err(error)) if tokio::time::Instant::now() >= deadline => {
                return Err(error)
                    .with_context(|| format!("failed to verify daemon identity on 127.0.0.1:{port}"));
            }
            Err(_) if tokio::time::Instant::now() >= deadline => {
                anyhow::bail!("timed out verifying daemon identity on 127.0.0.1:{port}");
            }
            _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
}

impl DaemonClient {
    #[cfg(test)]
    pub(crate) fn connected_for_test(port: u16, capability: String) -> Self {
        Self {
            client: build_daemon_http_client(),
            base_url: format!("http://127.0.0.1:{port}"),
            auth_token: None,
            memory_operator_capability: capability,
            active_chat_requests: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    pub(crate) fn disconnected_for_test() -> Self {
        Self::connected_for_test(0, "test-capability-0000000000000000".to_string())
            .with_base_url("test://disconnected".to_string())
    }

    #[cfg(test)]
    fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    pub async fn connect_for_setup(paths: &RuntimePaths) -> anyhow::Result<Self> {
        let client = Self::connect_control(paths).await?;
        let status: crate::daemon::protocol::ControlStatus =
            client.get_json("/v1/setup/status", &[]).await?;
        anyhow::ensure!(
            status.api_version == DAEMON_API_VERSION && status.data_root == paths.root,
            "daemon setup endpoint belongs to a different data root or API version"
        );
        Ok(client)
    }

    pub async fn apply_setup(
        &self,
        request: &crate::daemon::protocol::SetupRequest,
    ) -> anyhow::Result<crate::daemon::protocol::SetupResponse> {
        let response: crate::daemon::protocol::SetupResponse =
            self.post_json("/v1/setup", request).await?;
        if response.saved && !response.restart_required {
            self.wait_for_bootstrap(false)
                .await
                .context("configuration saved, but daemon runtime did not become ready")?;
        }
        Ok(response)
    }

    pub async fn connect_or_start(paths: &RuntimePaths) -> anyhow::Result<Self> {
        let client = Self::connect_control(paths).await?;
        let bootstrap = client.wait_for_bootstrap(true).await?;
        anyhow::ensure!(
            bootstrap.api_version == DAEMON_API_VERSION,
            "daemon API version mismatch"
        );
        anyhow::ensure!(
            bootstrap.data_root == paths.root,
            "daemon owns data root `{}`, expected `{}`",
            bootstrap.data_root,
            paths.root
        );
        Ok(client)
    }

    async fn wait_for_bootstrap(&self, fail_on_setup: bool) -> anyhow::Result<DaemonBootstrap> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), self.bootstrap()).await {
                Ok(Ok(bootstrap)) => {
                    anyhow::ensure!(
                        bootstrap.api_version == DAEMON_API_VERSION,
                        "daemon API version mismatch"
                    );
                    return Ok(bootstrap);
                }
                Ok(Err(error)) if fail_on_setup => {
                    if let Ok(resp) = self.client.get(format!("{}/health", self.base_url)).send().await {
                        if let Ok(val) = resp.json::<serde_json::Value>().await {
                            anyhow::ensure!(
                                val["status"] != "setup",
                                "daemon requires configuration; run miumiu setup"
                            );
                        }
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                }
                Err(_) if tokio::time::Instant::now() >= deadline => {
                    anyhow::bail!("timed out waiting for daemon bootstrap");
                }
                Ok(Err(error)) if tokio::time::Instant::now() >= deadline => return Err(error),
                _ => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    async fn connect_control(paths: &RuntimePaths) -> anyhow::Result<Self> {
        paths.bootstrap_directories()?;
        let config = crate::runtime::config::load_daemon_config(paths)?;
        if !crate::daemon::service::service_status(paths).running {
            let started = crate::daemon::service::service_start(paths).await;
            anyhow::ensure!(
                started.started,
                "failed to start required miumiu daemon: {}",
                started
                    .reason
                    .unwrap_or_else(|| "unknown startup failure".to_string())
            );
        }
        let http = build_daemon_http_client();
        let memory_operator_capability =
            verify_daemon_health_identity(&http, config.port, paths).await?;
        Ok(Self {
            client: http,
            base_url: format!("http://127.0.0.1:{}", config.port),
            auth_token: config.effective_auth_token(),
            memory_operator_capability,
            active_chat_requests: Arc::new(Mutex::new(HashMap::new())),
        })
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

    async fn decode_json_limited<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
        max_bytes: usize,
    ) -> anyhow::Result<T> {
        let status = response.status();
        let bytes = collect_response_bytes(response, max_bytes).await?;
        if !status.is_success() {
            let message = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| value.get("error").and_then(|v| v.as_str()).map(str::to_owned))
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
            anyhow::bail!("daemon returned HTTP {status}: {message}");
        }
        serde_json::from_slice(&bytes).context("daemon returned invalid control-plane JSON")
    }

    async fn decode_json<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> anyhow::Result<T> {
        self.decode_json_limited(response, MAX_CONTROL_RESPONSE_BYTES)
            .await
    }

    pub async fn bootstrap(&self) -> anyhow::Result<DaemonBootstrap> {
        self.get_json("/v1/bootstrap", &[]).await
    }

    pub async fn session(&self, session_id: &str) -> anyhow::Result<SessionSnapshot> {
        let seg = path_segment(session_id)?;
        let path = format!("/v1/sessions/{seg}");
        for attempt in 0..3 {
            let mut snapshot = SessionSnapshot {
                session_id: session_id.to_owned(),
                conversations: Vec::new(),
                tools: Vec::new(),
                next_cursor: None,
            };
            let mut cursor: Option<String> = None;
            let mut seen_cursors = std::collections::HashSet::new();
            loop {
                let mut req = self.client.get(format!("{}{path}", self.base_url));
                if let Some(c) = &cursor {
                    req = req.query(&[("cursor", c)]);
                }
                let response = self.request(req).send().await?;
                if response.status() == reqwest::StatusCode::CONFLICT
                    && cursor.is_some()
                    && attempt < 2
                {
                    break;
                }
                if !response.status().is_success() {
                    return self.decode_json(response).await;
                }
                let bytes = collect_response_bytes(
                    response,
                    crate::daemon::protocol::MAX_SESSION_PAGE_BYTES,
                )
                .await?;
                let page: SessionSnapshot = serde_json::from_slice(&bytes)?;
                anyhow::ensure!(page.session_id == session_id, "session page identity changed");
                cursor = page.next_cursor.clone();
                merge_session_page(&mut snapshot, page)?;
                let Some(next) = &cursor else {
                    return Ok(snapshot);
                };
                anyhow::ensure!(
                    seen_cursors.insert(next.clone()),
                    "daemon repeated a session cursor"
                );
            }
        }
        anyhow::bail!("session kept changing during pagination; retry opening it")
    }

    pub async fn submit_chat(
        &self,
        session_id: &str,
        submission: &ChatSubmission,
    ) -> anyhow::Result<ChatResponse> {
        let response = self
            .request(self.chat_submission_request(session_id, submission))
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = collect_response_bytes(response, MAX_DAEMON_ERROR_BYTES).await?;
            anyhow::bail!(
                "daemon chat failed with HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        if response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"))
        {
            return Ok(ChatResponse::Existing(self.decode_json(response).await?));
        }
        let request_id = response
            .headers()
            .get(DAEMON_REQUEST_ID_HEADER)
            .context("daemon chat response is missing its request id")?
            .to_str()
            .context("daemon chat response request id is invalid")?
            .to_string();
        self.active_chat_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), request_id.clone());
        let client = self.clone();
        let sess = session_id.to_string();
        let req_id_close = request_id.clone();
        let events = spawn_sse_connection(
            response,
            |event_type, data| {
                let Some(data) = data.filter(|_| !event_type.is_empty()) else {
                    return SseAction::Skip;
                };
                let terminal = matches!(event_type, "done" | "error");
                match parse_agent_event(event_type, data) {
                    Ok(event) => SseAction::Emit(event, terminal),
                    Err(error) => SseAction::Error {
                        message: error.to_string(),
                        stop: true,
                    },
                }
            },
            Some("daemon chat stream ended before a terminal event"),
            move || client.clear_chat_request(&sess, &req_id_close),
        );
        Ok(ChatResponse::Stream { request_id, events })
    }

    /// Return after durable admission. Dropping this response does not stop the run.
    pub async fn admit_chat(
        &self,
        session: &str,
        submission: &ChatSubmission,
    ) -> anyhow::Result<serde_json::Value> {
        let response = self
            .request(self.chat_submission_request(session, submission))
            .header("prefer", "respond-async")
            .send()
            .await?;
        self.decode_json(response).await
    }

    fn chat_submission_request(
        &self,
        session: &str,
        submission: &ChatSubmission,
    ) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/chat", self.base_url))
            .header("x-miumiu-harness-drafts", "1")
            .json(&serde_json::json!({
                "sessionId": session,
                "messageId": submission.message_id,
                "inputKind": submission.input_kind,
                "canonicalMessage": submission.canonical_message,
                "modelMessage": submission.model_message,
                "harness": submission.harness,
                "attachments": submission.attachments,
            }))
    }

    pub async fn session_harness(
        &self,
        session: &str,
    ) -> anyhow::Result<crate::daemon::harness::SessionHarnessView> {
        self.get_json(&format!("/v1/sessions/{}/harness", path_segment(session)?), &[])
            .await
    }

    pub async fn prefer_harness(
        &self,
        session: &str,
        profile: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        self.post_json(
            &format!("/v1/sessions/{}/harness", path_segment(session)?),
            &serde_json::json!({ "profile": profile }),
        )
        .await
    }

    pub async fn cancel_chat(&self, session_id: &str) -> anyhow::Result<()> {
        #[cfg(test)]
        if self.base_url == "test://disconnected" {
            return Ok(());
        }
        let Some(request_id) = self
            .active_chat_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
        else {
            return Ok(());
        };
        let response = self
            .request(
                self.client
                    .post(format!("{}/chat/{}/cancel", self.base_url, path_segment(session_id)?))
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
            .unwrap_or_else(|e| e.into_inner());
        if active.get(session_id).is_some_and(|id| id == request_id) {
            active.remove(session_id);
        }
    }

    pub async fn execute_memory(
        &self,
        command: &OperatorMemoryCommand,
    ) -> anyhow::Result<MemoryResponse> {
        let response = self
            .request(self.client.post(format!("{}/memory/operator", self.base_url)).json(command))
            .send()
            .await?;
        self.decode_json_limited(response, MAX_OPERATOR_RESPONSE_BYTES)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn post_artifact_snapshot(
        &self,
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
        let query = crate::daemon::protocol::ArtifactUploadQuery {
            operation_id,
            collection_id: crate::runtime::memory_record::record_ref_label(
                RecordRef::ArtifactCollection(collection_id),
            ),
            expected_collection_revision,
            observed_at_ms,
            media_type: media_type.to_string(),
        };
        let request = self
            .request(
                self.client
                    .post(format!("{}/memory/artifacts/snapshots", self.base_url))
                    .query(&query)
                    .header(reqwest::header::CONTENT_TYPE, media_type)
                    .header(reqwest::header::CONTENT_LENGTH, byte_len)
                    .body(reqwest::Body::wrap_stream(ReaderStream::new(
                        tokio::fs::File::from_std(file),
                    ))),
            )
            .send()
            .await?;
        self.decode_json_limited(request, MAX_OPERATOR_RESPONSE_BYTES)
            .await
    }

    pub async fn download_artifact_snapshot(
        &self,
        snapshot_id: ArtifactSnapshotId,
        output: &Path,
    ) -> anyhow::Result<MemoryDownloadReceipt> {
        self.download_memory_file(
            &format!("/memory/artifacts/snapshots/{snapshot_id}/content"),
            output,
            MAX_ARTIFACT_SNAPSHOT_BYTES,
        )
        .await
    }

    pub async fn download_evidence_source(
        &self,
        evidence_id: EvidenceId,
        output: &Path,
    ) -> anyhow::Result<MemoryDownloadReceipt> {
        self.download_memory_file(
            &format!("/memory/evidence/{evidence_id}/source"),
            output,
            MAX_EVIDENCE_TEXT_BYTES,
        )
        .await
    }

    async fn download_memory_file(
        &self,
        path: &str,
        output: &Path,
        max_bytes: usize,
    ) -> anyhow::Result<MemoryDownloadReceipt> {
        let response = self
            .request(self.client.get(format!("{}{}", self.base_url, path)))
            .send()
            .await?;
        stream_verified_download(response, output, max_bytes).await
    }

    pub fn parse_runtime_event(data: &str) -> anyhow::Result<DaemonEvent> {
        serde_json::from_str(data).context("daemon returned an invalid runtime event")
    }

    pub async fn runtime_events(&self, session_id: &str) -> anyhow::Result<OwnedRuntimeEvents> {
        let response = self
            .request(
                self.client
                    .get(format!("{}/v1/events", self.base_url))
                    .query(&[("sessionId", session_id), ("harness", "true")]),
            )
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!("daemon event stream failed with HTTP {}", response.status());
        }
        Ok(spawn_sse_connection(
            response,
            |event_type, data| {
                let Some(data) = data.filter(|_| event_type == "runtime") else {
                    return SseAction::Skip;
                };
                match Self::parse_runtime_event(data) {
                    Ok(event) => SseAction::Emit(event, false),
                    Err(error) => SseAction::Error {
                        message: error.to_string(),
                        stop: false,
                    },
                }
            },
            None,
            || {},
        ))
    }

    pub async fn work_create(
        &self,
        body: &crate::work::WorkCreateRequest,
    ) -> anyhow::Result<crate::work::WorkReceipt> {
        self.work_post("/v1/work-items", body.operation_id, body)
            .await
    }

    pub async fn work_command(
        &self,
        id: miumiu_core::WorkId,
        body: &crate::work::WorkCommandRequest,
    ) -> anyhow::Result<crate::work::WorkReceipt> {
        self.work_post(
            &format!("/v1/work-items/{id}/commands"),
            body.operation_id,
            body,
        )
        .await
    }

    async fn work_post(
        &self,
        path: &str,
        operation: OperationId,
        body: &impl serde::Serialize,
    ) -> anyhow::Result<crate::work::WorkReceipt> {
        let response = self
            .request(self.client.post(format!("{}{}", self.base_url, path)))
            .header(DAEMON_REQUEST_ID_HEADER, operation.to_string())
            .json(body)
            .send()
            .await?;
        self.decode_json(response).await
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

fn merge_session_page(
    snapshot: &mut SessionSnapshot,
    page: SessionSnapshot,
) -> anyhow::Result<()> {
    for mut turn in page.conversations {
        if let Some(previous) = snapshot
            .conversations
            .last_mut()
            .filter(|last| last.run_id == turn.run_id)
        {
            anyhow::ensure!(
                previous.session_id == turn.session_id
                    && previous.status == turn.status
                    && previous.disposition == turn.disposition
                    && previous.completed_at_ts == turn.completed_at_ts,
                "session turn changed between pages"
            );
            if let (Some(last), Some(first)) = (previous.items.last(), turn.items.first()) {
                anyhow::ensure!(
                    first.sequence > last.sequence,
                    "session page repeated or reordered items"
                );
            }
            previous.items.append(&mut turn.items);
        } else {
            anyhow::ensure!(
                !snapshot
                    .conversations
                    .iter()
                    .any(|last| last.run_id == turn.run_id),
                "session page repeated a turn"
            );
            snapshot.conversations.push(turn);
        }
    }
    snapshot.tools.extend(page.tools);
    Ok(())
}

pub fn parse_agent_event(event_type: &str, data: &str) -> anyhow::Result<AgentEvent> {
    #[derive(serde::Deserialize)]
    struct TurnStartData {
        turn: usize,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ProgressData {
        epoch: u64,
        model_iterations: u64,
        compacted_messages: u64,
        usage: crate::agent::types::TokenUsage,
    }
    #[derive(serde::Deserialize)]
    struct ToolStartData {
        tool_name: String,
        tool_call_id: String,
        arguments: serde_json::Value,
        effect_contract: crate::tools::types::ToolEffectContract,
    }
    #[derive(serde::Deserialize)]
    struct ToolEndData {
        tool_name: String,
        tool_call_id: String,
        result: String,
        outcome: ToolOutcome,
        error: Option<String>,
    }

    Ok(match event_type {
        "text_delta" => AgentEvent::TextDelta { delta: data.into() },
        "reasoning" => AgentEvent::Reasoning { delta: data.into() },
        "error" => AgentEvent::Error { message: data.into() },
        "harness_draft" => AgentEvent::HarnessDraft {
            draft: serde_json::from_str(data).context("invalid harness draft event")?,
        },
        "turn_start" => AgentEvent::TurnStart {
            turn: serde_json::from_str::<TurnStartData>(data)
                .context("invalid turn_start event")?
                .turn,
        },
        "progress" => {
            let p: ProgressData = serde_json::from_str(data).context("invalid progress event")?;
            AgentEvent::Progress {
                epoch: p.epoch,
                model_iterations: p.model_iterations,
                compacted_messages: p.compacted_messages,
                usage: p.usage,
            }
        }
        "tool_start" => {
            let p: ToolStartData =
                serde_json::from_str(data).context("invalid tool_start event")?;
            AgentEvent::ToolStart {
                tool_name: p.tool_name,
                tool_call_id: p.tool_call_id,
                arguments: p.arguments,
                effect_contract: p.effect_contract,
                memory_exposure: crate::tools::types::MemoryExposureContract::none(),
            }
        }
        "tool_end" => {
            let p: ToolEndData = serde_json::from_str(data).context("invalid tool_end event")?;
            AgentEvent::ToolEnd {
                tool_name: p.tool_name,
                tool_call_id: p.tool_call_id,
                result: p.result,
                success: p.outcome.is_success(),
                outcome: p.outcome,
                error: p.error,
            }
        }
        "done" => AgentEvent::Done {
            stop_reason: match data.trim() {
                "" | "unknown" => crate::llm::types::StopReason::Unknown,
                "stop" => crate::llm::types::StopReason::Stop,
                "length" => crate::llm::types::StopReason::Length,
                "tool_calls" => crate::llm::types::StopReason::ToolCalls,
                "content_filter" => crate::llm::types::StopReason::ContentFilter,
                "iteration_limit" => crate::llm::types::StopReason::IterationLimit,
                "token_budget" => crate::llm::types::StopReason::TokenBudget,
                "deadline" => crate::llm::types::StopReason::Deadline,
                other => crate::llm::types::StopReason::Other(other.to_string()),
            },
            usage: Default::default(),
        },
        _ => anyhow::bail!("daemon returned unsupported SSE event `{event_type}`"),
    })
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
    let byte_len = header_value(headers, reqwest::header::CONTENT_LENGTH.as_str())?
        .parse::<u64>()
        .context("invalid memory download content length")?;
    anyhow::ensure!(
        byte_len > 0 && byte_len <= max_bytes as u64,
        "memory download length exceeds its route limit"
    );
    let expected_digest = header_value(headers, MEMORY_CONTENT_DIGEST_HEADER)?.to_string();
    anyhow::ensure!(
        expected_digest.len() == 64 && expected_digest.bytes().all(|b| b.is_ascii_hexdigit()),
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
            hasher.finalize().to_hex().as_str() == expected_digest.to_ascii_lowercase(),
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

    fn decode_sse_bytes(body: &[u8]) -> Vec<AgentEvent> {
        let mut decoder = SseDecoder::default();
        let mut out = Vec::new();
        for b in body {
            if let Some(frame) = decoder.push(*b).unwrap() {
                let (ev, data) = sse_fields(&frame);
                if let Some(data) = data.filter(|_| !ev.is_empty()) {
                    out.push(parse_agent_event(ev, &data).unwrap());
                }
            }
        }
        out
    }

    #[test]
    fn sse_parser_preserves_whitespace_empty_deltas_and_progress() {
        let body = b"event: text_delta\r\ndata:  hello \r\n\r\nevent: text_delta\ndata: \ndata: \n\nevent: reasoning\ndata:\n\nevent: reasoning\n\nevent: turn_start\ndata: {\"turn\":2}\n\nevent: progress\ndata: {\"epoch\":3,\"modelIterations\":4,\"compactedMessages\":5,\"usage\":{\"input_tokens\":6,\"output_tokens\":7,\"total_tokens\":13}}\n\n: heartbeat\n\n";
        let events = decode_sse_bytes(body);
        assert!(matches!(&events[0], AgentEvent::TextDelta { delta } if delta == " hello "));
        assert!(matches!(&events[1], AgentEvent::TextDelta { delta } if delta == "\n"));
        assert!(matches!(&events[2], AgentEvent::Reasoning { delta } if delta.is_empty()));
        assert!(matches!(&events[3], AgentEvent::Reasoning { delta } if delta.is_empty()));
        assert!(matches!(&events[4], AgentEvent::TurnStart { turn: 2 }));
        assert!(matches!(
            &events[5],
            AgentEvent::Progress { epoch: 3, model_iterations: 4, compacted_messages: 5, usage }
            if usage.total_tokens == 13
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
            AgentEvent::ToolStart { effect_contract, .. }
            if effect_contract == ToolEffectContract::idempotent_write().with_idempotency_key_support()
        ));

        let end = parse_agent_event(
            "tool_end",
            r#"{"tool_name":"write","tool_call_id":"call-1","result":"failed","success":true,"outcome":"effectUnknown","error":"timeout"}"#,
        )
        .unwrap();
        assert!(matches!(
            end,
            AgentEvent::ToolEnd { success: false, outcome: ToolOutcome::EffectUnknown, .. }
        ));
    }

    #[tokio::test]
    async fn connect_for_setup_rejects_impostor_without_sending_secrets() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&paths.pid_file, format!("{}\n", std::process::id())).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "daemon": { "port": port, "authToken": "secret-bearer-token" }
            })
            .to_string(),
        )
        .unwrap();

        let leaked_secret = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let leaked_secret_srv = leaked_secret.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if req.contains("x-miumiu-memory-capability")
                || req.contains("authorization:")
                || req.contains("/v1/setup")
            {
                leaked_secret_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let body = r#"{"status":"setup"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let err = DaemonClient::connect_for_setup(&paths)
            .await
            .err()
            .expect("impostor without identity proof must be rejected");
        assert!(
            err.to_string().contains("identity proof"),
            "unexpected error: {err}"
        );
        server.await.unwrap();
        assert!(!leaked_secret.load(std::sync::atomic::Ordering::SeqCst));
    }
}
