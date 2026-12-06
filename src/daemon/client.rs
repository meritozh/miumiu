use crate::agent::types::AgentEvent;
use crate::daemon::memory_wire::{
    digest_hex, MemoryOperatorRequestV1, MemoryOperatorResponseV1, MEMORY_API_VERSION_HEADER,
    MEMORY_COLLECTION_ID_HEADER, MEMORY_CONTENT_DIGEST_HEADER, MEMORY_EXPECTED_REVISION_HEADER,
    MEMORY_OBSERVED_AT_HEADER, MEMORY_OPERATION_ID_HEADER, MEMORY_OPERATOR_API_VERSION,
    MEMORY_OPERATOR_CAPABILITY_HEADER, MEMORY_REQUEST_ID_HEADER, MEMORY_SOURCE_RUN_HEADER,
    MEMORY_SOURCE_SESSION_HEADER, MEMORY_SOURCE_STATE_REVISION_HEADER,
};
use crate::daemon::protocol::{
    ChatNewRequest, CreateProjectRequest, DaemonBootstrap, DaemonEvent, ForkSessionRequest,
    ModelRouteRequest, RecentLogs, SessionHistoryRequest, SessionHistoryResponse, SessionSnapshot,
    SettingsSnapshot, ToolExecuteRequest, ToolExecuteResponse, UpdateProjectRequest,
    UpdateSessionRequest, UpdateSettingsRequest, UpdateSettingsResponse, DAEMON_API_VERSION,
    DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER, MAX_SESSION_PAGE_BYTES,
};
use crate::runtime::conversation::AttachmentRef;
use crate::runtime::store::{ChatSessionSummary, ProjectRecord};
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

/// A desktop submission retains this identity until its outcome is known.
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
pub struct OwnedAgentEvents {
    receiver: Option<tokio::sync::mpsc::Receiver<Result<AgentEvent, String>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl OwnedAgentEvents {
    pub async fn recv(&mut self) -> Option<Result<AgentEvent, String>> {
        self.receiver.as_mut()?.recv().await
    }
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
    fn into_receiver(mut self) -> tokio::sync::mpsc::Receiver<Result<AgentEvent, String>> {
        // Legacy terminal callers retain their receiver-owned cancellation.
        self.task.take();
        self.receiver.take().expect("live event receiver")
    }
}
impl Drop for OwnedAgentEvents {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub struct OwnedRuntimeEvents {
    receiver: Option<tokio::sync::mpsc::Receiver<Result<DaemonEvent, String>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl OwnedRuntimeEvents {
    pub async fn recv(&mut self) -> Option<Result<DaemonEvent, String>> {
        self.receiver.as_mut()?.recv().await
    }
    pub async fn shutdown(mut self) {
        self.receiver.take();
        if let Some(mut task) = self.task.take() {
            if tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}
impl Drop for OwnedRuntimeEvents {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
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

enum HealthIdentityCheck {
    Verified(String),
    OwnedUnverifiedDaemon { pid: u32 },
}

async fn verify_daemon_health_identity<F>(
    http: &reqwest::Client,
    port: u16,
    paths: &RuntimePaths,
    allow_owned_replacement: bool,
    inspect_process: F,
) -> anyhow::Result<HealthIdentityCheck>
where
    F: FnOnce(u32) -> Option<miumiu_contracts::daemon::LocalProcessInfo>,
{
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let response = http
        .get(format!("http://127.0.0.1:{port}/health"))
        .header(
            miumiu_contracts::daemon::DAEMON_HEALTH_NONCE_HEADER,
            &nonce,
        )
        .send()
        .await
        .with_context(|| format!("failed to verify daemon identity on 127.0.0.1:{port}"))?;
    anyhow::ensure!(
        response.status() == reqwest::StatusCode::OK,
        "refusing to connect to listener on 127.0.0.1:{port}: /health returned HTTP {}",
        response.status().as_u16()
    );
    let proof = response
        .headers()
        .get(miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let health_body = collect_response_bytes(
        response,
        miumiu_contracts::daemon::DAEMON_MAX_HEALTH_BODY_BYTES,
    )
    .await
    .context("failed to read daemon /health payload")?;
    let capability =
        crate::daemon::memory_wire::read_capability(&paths.memory_operator_capability()).ok();
    let proof_valid = capability.as_deref().is_some_and(|cap| {
        miumiu_contracts::daemon::verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            &paths.root,
            &nonce,
            &proof,
        )
    });
    if !proof_valid {
        if allow_owned_replacement {
            if let Ok(health_json) = serde_json::from_slice::<serde_json::Value>(&health_body) {
                if let Some(pid) =
                    miumiu_contracts::daemon::identify_owned_unverified_daemon_with(
                        Path::new(&paths.pid_file),
                        &paths.root,
                        Some(&RuntimePaths::default_root()),
                        &health_json,
                        inspect_process,
                    )
                {
                    return Ok(HealthIdentityCheck::OwnedUnverifiedDaemon { pid });
                }
            }
        }
        anyhow::bail!(
            "refusing to connect to unverified listener on 127.0.0.1:{port}: daemon identity proof missing or invalid"
        );
    }
    Ok(HealthIdentityCheck::Verified(
        capability.expect("proof_valid implies capability"),
    ))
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
        Self {
            client: build_daemon_http_client(),
            base_url: "test://disconnected".to_string(),
            auth_token: None,
            memory_operator_capability: "test-capability-0000000000000000".to_string(),
            active_chat_requests: Arc::new(Mutex::new(HashMap::new())),
        }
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
            // First setup transfers the same authenticated socket to Runtime.
            // Wait here so a following bootstrap cannot race the setup listener.
            tokio::time::timeout(std::time::Duration::from_secs(45), async {
                loop {
                    if let Ok(Ok(bootstrap)) =
                        tokio::time::timeout(std::time::Duration::from_secs(2), self.bootstrap())
                            .await
                    {
                        anyhow::ensure!(
                            bootstrap.api_version == DAEMON_API_VERSION,
                            "daemon API version mismatch after setup"
                        );
                        return Ok::<(), anyhow::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
            .await
            .context("configuration saved, but daemon runtime did not become ready")??;
        }
        Ok(response)
    }

    pub async fn connect_or_start(paths: &RuntimePaths) -> anyhow::Result<Self> {
        let client = Self::connect_control(paths).await?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
        let bootstrap = loop {
            match client.bootstrap().await {
                Ok(bootstrap) => break bootstrap,
                Err(error) => {
                    // The setup listener hands this socket to the full runtime.
                    let status = client
                        .client
                        .get(format!("{}/health", client.base_url))
                        .send()
                        .await;
                    if let Ok(response) = status {
                        if let Ok(value) = response.json::<serde_json::Value>().await {
                            anyhow::ensure!(
                                value["status"] != "setup",
                                "daemon requires configuration; run miumiu setup"
                            );
                        }
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        };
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

    async fn connect_control(paths: &RuntimePaths) -> anyhow::Result<Self> {
        Self::connect_control_with(
            paths,
            miumiu_contracts::daemon::inspect_local_process,
            |p| {
                let started = crate::daemon::service::service_start(p);
                anyhow::ensure!(
                    started.started,
                    "failed to start required miumiu daemon: {}",
                    started
                        .reason
                        .unwrap_or_else(|| "unknown startup failure".to_string())
                );
                Ok(())
            },
        )
        .await
    }

    async fn connect_control_with<I, S>(
        paths: &RuntimePaths,
        inspect_process: I,
        mut start_daemon: S,
    ) -> anyhow::Result<Self>
    where
        I: Fn(u32) -> Option<miumiu_contracts::daemon::LocalProcessInfo>,
        S: FnMut(&RuntimePaths) -> anyhow::Result<()>,
    {
        paths.bootstrap_directories()?;
        let config = crate::runtime::config::load_daemon_config(paths)?;
        let status = crate::daemon::service::service_status(paths);
        let was_running = status.running;
        if !was_running {
            start_daemon(paths)?;
        }
        anyhow::ensure!(
            poll_health(config.port, 45_000).await,
            "miumiu daemon did not become healthy on port {}",
            config.port
        );
        let http = build_daemon_http_client();
        let memory_operator_capability = match verify_daemon_health_identity(
            &http,
            config.port,
            paths,
            was_running,
            &inspect_process,
        )
        .await?
        {
            HealthIdentityCheck::Verified(capability) => capability,
            HealthIdentityCheck::OwnedUnverifiedDaemon { pid } => {
                tracing::warn!(
                    pid,
                    port = config.port,
                    "replacing outdated miumiu daemon that lacks valid identity proof"
                );
                let pid_file = std::path::PathBuf::from(&paths.pid_file);
                tokio::task::spawn_blocking(move || {
                    miumiu_contracts::daemon::stop_daemon_pid(
                        &pid_file,
                        pid,
                        miumiu_contracts::daemon::DAEMON_STOP_TIMEOUT,
                    )
                })
                .await
                .map_err(|e| anyhow::anyhow!("join error: {e}"))??;
                start_daemon(paths)?;
                anyhow::ensure!(
                    poll_health(config.port, 45_000).await,
                    "miumiu daemon did not become healthy on port {}",
                    config.port
                );
                match verify_daemon_health_identity(
                    &http,
                    config.port,
                    paths,
                    false,
                    &inspect_process,
                )
                .await?
                {
                    HealthIdentityCheck::Verified(capability) => capability,
                    HealthIdentityCheck::OwnedUnverifiedDaemon { .. } => unreachable!(),
                }
            }
        };
        let client = Self {
            client: http,
            base_url: format!("http://127.0.0.1:{}", config.port),
            auth_token: config.auth_token.or_else(|| {
                std::env::var("MIUMIU_DAEMON_TOKEN")
                    .ok()
                    .filter(|token| !token.is_empty())
            }),
            memory_operator_capability,
            active_chat_requests: Arc::new(Mutex::new(HashMap::new())),
        };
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
        let mut url = reqwest::Url::parse(&self.base_url)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid daemon URL"))?
            .extend(["v1", "sessions", session_id]);
        // Clear/undo or a running turn can invalidate a cursor. Retry a bounded
        // number of complete reads, never combine pages from different views.
        for attempt in 0..3 {
            let mut snapshot = SessionSnapshot {
                session_id: session_id.to_owned(),
                conversations: Vec::new(),
                tools: Vec::new(),
                next_cursor: None,
            };
            let mut cursor: Option<String> = None;
            let mut seen_cursors = std::collections::HashSet::new();
            let mut throttle_retries = 0;
            loop {
                let mut request = self.client.get(url.clone());
                if let Some(cursor) = &cursor {
                    request = request.query(&[("cursor", cursor)]);
                }
                let response = self.request(request).send().await?;
                if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                    && throttle_retries < 3
                {
                    // All history pages share the daemon's request budget.
                    // Retain completed pages and retry this exact cursor after
                    // the server's bounded (at most 60 second) sliding window.
                    let retry_after = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(1)
                        .clamp(1, 60);
                    drop(response);
                    throttle_retries += 1;
                    tokio::time::sleep(std::time::Duration::from_secs(retry_after)).await;
                    continue;
                }
                throttle_retries = 0;
                if response.status() == reqwest::StatusCode::CONFLICT
                    && cursor.is_some()
                    && attempt < 2
                {
                    break;
                }
                if !response.status().is_success() {
                    return self.decode_json(response).await;
                }
                let bytes = collect_response_bytes(response, MAX_SESSION_PAGE_BYTES).await?;
                let page: SessionSnapshot = serde_json::from_slice(&bytes)?;
                anyhow::ensure!(
                    page.session_id == session_id,
                    "session page identity changed"
                );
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

    pub async fn read_working_context(
        &self,
        session: &str,
        run: &str,
    ) -> anyhow::Result<Option<crate::daemon::protocol::WorkingContextView>> {
        anyhow::ensure!(
            ![session, run].iter().any(|s| matches!(*s, "" | "." | "..")),
            "invalid working-context identity"
        );
        let mut url = reqwest::Url::parse(&self.base_url)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid daemon URL"))?
            .pop_if_empty()
            .extend(["v1", "sessions", session, "runs", run, "working-context"]);
        let response = self.request(self.client.get(url)).send().await?;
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

    pub async fn run_session_command(
        &self,
        session_id: &str,
        request: &crate::daemon::protocol::SessionCommandRequest,
    ) -> anyhow::Result<crate::runtime::conversation::ConversationTurnRecord> {
        self.post_json(&format!("/v1/sessions/{session_id}/commands"), request)
            .await
    }

    pub async fn add_session_notice(
        &self,
        session_id: &str,
        request: &crate::daemon::protocol::SessionNoticeRequest,
    ) -> anyhow::Result<crate::runtime::conversation::ConversationTurnRecord> {
        self.post_json(&format!("/v1/sessions/{session_id}/notices"), request)
            .await
    }

    pub async fn read_context(
        &self,
        request: &crate::runtime::context::ContextReadRequest,
    ) -> anyhow::Result<serde_json::Value> {
        let response: crate::daemon::protocol::ContextReadResponse =
            self.post_json("/context/read", request).await?;
        anyhow::ensure!(response.ok, "context read failed");
        Ok(response.value)
    }

    pub async fn read_context_text(
        &self,
        request: &crate::daemon::protocol::ContextTextRequest,
    ) -> anyhow::Result<crate::daemon::protocol::ContextTextResponse> {
        self.post_json("/context/source-text", request).await
    }

    pub async fn update_graph_constraints(
        &self,
        run_id: &str,
        request: &crate::daemon::protocol::GraphConstraintsRequest,
    ) -> anyhow::Result<crate::runtime::graph::model::GraphRun> {
        let response: crate::daemon::protocol::GraphConstraintsResponse = self
            .post_json(&format!("/graph/runs/{run_id}/constraints"), request)
            .await?;
        anyhow::ensure!(response.ok, "constraint update failed");
        Ok(response.run)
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
        self.workspace_files_for(None, None).await
    }

    pub async fn workspace_files_for(
        &self,
        project_id: Option<&str>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let mut query = Vec::new();
        if let Some(pid) = project_id {
            query.push(("projectId", pid.to_string()));
        }
        if let Some(sid) = session_id {
            query.push(("sessionId", sid.to_string()));
        }
        let response: crate::daemon::protocol::WorkspaceFiles =
            self.get_json("/v1/workspace/files", &query).await?;
        Ok(response.files)
    }

    pub async fn list_projects(&self) -> anyhow::Result<Vec<ProjectRecord>> {
        #[derive(serde::Deserialize)]
        struct Resp {
            projects: Vec<ProjectRecord>,
        }
        let resp: Resp = self.get_json("/v1/projects", &[]).await?;
        Ok(resp.projects)
    }

    pub async fn create_project(
        &self,
        name: &str,
        workspace_root: Option<String>,
        instructions: Option<String>,
    ) -> anyhow::Result<ProjectRecord> {
        self.post_json(
            "/v1/projects",
            &CreateProjectRequest {
                name: name.to_string(),
                workspace_root,
                instructions,
            },
        )
        .await
    }

    pub async fn update_project(
        &self,
        project_id: &str,
        request: &UpdateProjectRequest,
    ) -> anyhow::Result<ProjectRecord> {
        self.patch_json(&format!("/v1/projects/{project_id}"), request)
            .await
    }

    pub async fn delete_project(&self, project_id: &str) -> anyhow::Result<()> {
        let _: serde_json::Value = self
            .delete_json(&format!("/v1/projects/{project_id}"))
            .await?;
        Ok(())
    }

    pub async fn create_session_in_project(
        &self,
        project_id: Option<String>,
        title: Option<String>,
    ) -> anyhow::Result<ChatSessionSummary> {
        #[derive(serde::Deserialize)]
        struct Resp {
            session: ChatSessionSummary,
        }
        let resp: Resp = self
            .post_json("/chat/new", &ChatNewRequest { project_id, title })
            .await?;
        Ok(resp.session)
    }

    pub async fn update_session(
        &self,
        session_id: &str,
        request: &UpdateSessionRequest,
    ) -> anyhow::Result<ChatSessionSummary> {
        self.patch_json(&format!("/v1/sessions/{session_id}"), request)
            .await
    }

    pub async fn delete_session(&self, session_id: &str) -> anyhow::Result<()> {
        let _: serde_json::Value = self
            .delete_json(&format!("/v1/sessions/{session_id}"))
            .await?;
        Ok(())
    }

    pub async fn truncate_session_from(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<SessionHistoryResponse> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/history"),
            &SessionHistoryRequest::TruncateFrom {
                run_id: run_id.to_string(),
            },
        )
        .await
    }

    pub async fn fork_session(
        &self,
        session_id: &str,
        up_to_run_id: Option<String>,
        title: Option<String>,
    ) -> anyhow::Result<ChatSessionSummary> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/fork"),
            &ForkSessionRequest {
                up_to_run_id,
                title,
            },
        )
        .await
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
        self.send_chat_submission(
            session_id,
            &ChatSubmission::new(canonical_message.into(), model_message.into()),
        )
        .await
    }

    pub async fn submit_chat(
        &self,
        session_id: &str,
        submission: &ChatSubmission,
    ) -> anyhow::Result<ChatResponse> {
        let response = self.send_chat_submission(session_id, submission).await?;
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
            .context("missing request id")?
            .to_str()?
            .to_string();
        let events = self.agent_event_connection(response, session_id.into())?;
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
        self.client.post(format!("{}/chat", self.base_url)).header("x-miumiu-harness-drafts","1").json(&serde_json::json!({
            "sessionId":session, "messageId":submission.message_id, "inputKind":submission.input_kind,
            "message":submission.canonical_message, "canonicalMessage":submission.canonical_message,
            "modelMessage":submission.model_message, "harness":submission.harness,
            "attachments":submission.attachments,
        }))
    }

    pub async fn session_harness(
        &self,
        session: &str,
    ) -> anyhow::Result<crate::daemon::harness::SessionHarnessView> {
        self.get_json(
            &format!("/v1/sessions/{}/harness", Self::path_segment(session)?),
            &[],
        )
        .await
    }
    pub async fn prefer_harness(
        &self,
        session: &str,
        profile: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        self.post_json(
            &format!("/v1/sessions/{}/harness", Self::path_segment(session)?),
            &serde_json::json!({"profile":profile}),
        )
        .await
    }
    pub(crate) fn path_segment(value: &str) -> anyhow::Result<String> {
        anyhow::ensure!(
            !value.is_empty()
                && !matches!(value, "." | "..")
                && !value.chars().any(char::is_control),
            "invalid path component"
        );
        let mut url = reqwest::Url::parse("http://localhost/")?;
        url.path_segments_mut()
            .expect("hierarchical URL")
            .push(value);
        Ok(url.path().trim_start_matches('/').to_string())
    }

    async fn send_chat_submission(
        &self,
        session_id: &str,
        submission: &ChatSubmission,
    ) -> anyhow::Result<reqwest::Response> {
        let response = self
            .request(self.chat_submission_request(session_id, submission))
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
        Ok(self
            .agent_event_connection(response, session_id)?
            .into_receiver())
    }

    fn agent_event_connection(
        &self,
        response: reqwest::Response,
        session_id: String,
    ) -> anyhow::Result<OwnedAgentEvents> {
        let request_id = response
            .headers()
            .get(DAEMON_REQUEST_ID_HEADER)
            .context("daemon chat response is missing its request id")?
            .to_str()
            .context("daemon chat response request id is invalid")?
            .to_string();
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let client = self.clone();
        let task = tokio::spawn(async move {
            let mut stream = response.bytes_stream();
            let mut decoder = SseDecoder::default();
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
                    let Some(data) = data else {
                        continue;
                    };
                    if event_type.is_empty() {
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
                // Closing a subscriber leaves execution with its daemon owner.
            }
            client.clear_chat_request(&session_id, &request_id);
        });
        Ok(OwnedAgentEvents {
            receiver: Some(rx),
            task: Some(task),
        })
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

    pub async fn cancel_chat_request(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> anyhow::Result<()> {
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

    pub async fn set_chat_route(
        &self,
        provider: &str,
        model: &str,
        reasoning_effort: Option<crate::llm::types::ReasoningEffort>,
    ) -> anyhow::Result<()> {
        let response = self
            .request(
                self.client
                    .post(format!("{}/v1/models/chat-route", self.base_url))
                    .json(&ModelRouteRequest {
                        provider: provider.to_string(),
                        model: model.to_string(),
                        reasoning_effort,
                    }),
            )
            .send()
            .await?;
        let _: serde_json::Value = self.decode_json(response).await?;
        Ok(())
    }

    pub async fn get_settings(&self) -> anyhow::Result<SettingsSnapshot> {
        self.get_json("/v1/settings", &[]).await
    }

    pub async fn update_settings(
        &self,
        request: &UpdateSettingsRequest,
    ) -> anyhow::Result<UpdateSettingsResponse> {
        self.post_json("/v1/settings", request).await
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
                    .query(&[("sessionId", session_id), ("harness", "true")]),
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
        let mut stream = self.owned_runtime_events(session_id).await?;
        stream.task.take();
        Ok(stream.receiver.take().expect("live receiver"))
    }

    pub async fn owned_runtime_events(
        &self,
        session_id: &str,
    ) -> anyhow::Result<OwnedRuntimeEvents> {
        let response = self.events(session_id).await?;
        self.runtime_event_connection(response)
    }

    pub async fn owned_work_events(&self) -> anyhow::Result<OwnedRuntimeEvents> {
        let response = self
            .request(
                self.client
                    .get(format!("{}/v1/events", self.base_url))
                    .query(&[("scope", "work")]),
            )
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "daemon work event stream failed with HTTP {}",
                response.status()
            );
        }
        self.runtime_event_connection(response)
    }

    fn runtime_event_connection(
        &self,
        response: reqwest::Response,
    ) -> anyhow::Result<OwnedRuntimeEvents> {
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let task = tokio::spawn(async move {
            let mut stream = response.bytes_stream();
            let mut decoder = SseDecoder::default();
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
                for byte in chunk {
                    let frame = match decoder.push(byte) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => continue,
                        Err(error) => {
                            let _ = tx.send(Err(error.to_string())).await;
                            return;
                        }
                    };
                    let (event_type, data) = sse_fields(&frame);
                    if event_type != "runtime" {
                        continue;
                    }
                    let Some(data) = data else {
                        continue;
                    };
                    let event = Self::parse_runtime_event(&data).map_err(|error| error.to_string());
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
            }
        });
        Ok(OwnedRuntimeEvents {
            receiver: Some(rx),
            task: Some(task),
        })
    }

    pub async fn work_create(
        &self,
        body: &crate::work::WorkCreateRequest,
    ) -> anyhow::Result<crate::work::WorkReceipt> {
        self.work_post("/v1/work-items", body.operation_id, body, None)
            .await
    }
    pub async fn work_create_at(
        &self,
        body: &crate::work::WorkCreateRequest,
        binding: &crate::work::WorkStoreBinding,
    ) -> anyhow::Result<crate::work::WorkReceipt> {
        self.work_post("/v1/work-items", body.operation_id, body, Some(binding))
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
            None,
        )
        .await
    }
    pub async fn work_command_at(
        &self,
        id: miumiu_core::WorkId,
        body: &crate::work::WorkCommandRequest,
        binding: &crate::work::WorkStoreBinding,
    ) -> anyhow::Result<crate::work::WorkReceipt> {
        self.work_post(
            &format!("/v1/work-items/{id}/commands"),
            body.operation_id,
            body,
            Some(binding),
        )
        .await
    }
    pub async fn read_work_notifications(
        &self,
        body: &crate::work::ReadNotifications,
    ) -> anyhow::Result<crate::work::ReadNotificationsResult> {
        self.read_work_notifications_at(body, None).await
    }
    pub async fn read_work_notifications_at(
        &self,
        body: &crate::work::ReadNotifications,
        binding: Option<&crate::work::WorkStoreBinding>,
    ) -> anyhow::Result<crate::work::ReadNotificationsResult> {
        let mut request = self
            .request(
                self.client
                    .post(format!("{}/v1/work-notifications/read", self.base_url)),
            )
            .header(DAEMON_REQUEST_ID_HEADER, uuid::Uuid::new_v4().to_string())
            .json(body);
        if let Some(binding) = binding {
            request = request.header(
                super::work_wire::WORK_STORE_HEADER,
                serde_json::to_string(binding)?,
            );
        }
        self.decode_json(request.send().await?).await
    }
    async fn work_post(
        &self,
        path: &str,
        operation: OperationId,
        body: &impl serde::Serialize,
        binding: Option<&crate::work::WorkStoreBinding>,
    ) -> anyhow::Result<crate::work::WorkReceipt> {
        let mut request = self
            .request(self.client.post(format!("{}{}", self.base_url, path)))
            .header(DAEMON_REQUEST_ID_HEADER, operation.to_string())
            .json(body);
        if let Some(binding) = binding {
            request = request.header(
                super::work_wire::WORK_STORE_HEADER,
                serde_json::to_string(binding)?,
            );
        }
        self.decode_json(request.send().await?).await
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

    pub async fn patch_json<T, B>(&self, path: &str, body: &B) -> anyhow::Result<T>
    where
        T: serde::de::DeserializeOwned,
        B: serde::Serialize + ?Sized,
    {
        let response = self
            .request(
                self.client
                    .patch(format!("{}{}", self.base_url, path))
                    .json(body),
            )
            .send()
            .await?;
        self.decode_json(response).await
    }

    pub async fn delete_json<T>(&self, path: &str) -> anyhow::Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let response = self
            .request(self.client.delete(format!("{}{}", self.base_url, path)))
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

fn merge_session_page(snapshot: &mut SessionSnapshot, page: SessionSnapshot) -> anyhow::Result<()> {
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

#[derive(Default)]
struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    /// Process even a coalesced HTTP chunk one frame at a time. No allocation
    /// can grow with the chunk or with the cumulative stream length.
    fn push(&mut self, byte: u8) -> anyhow::Result<Option<String>> {
        anyhow::ensure!(
            self.buffer.len() < MAX_SSE_BUFFER_BYTES,
            "daemon SSE frame exceeded the buffer limit"
        );
        self.buffer.push(byte);
        let delimiter = if self.buffer.ends_with(b"\r\n\r\n") {
            4
        } else if self.buffer.ends_with(b"\n\n") {
            2
        } else {
            return Ok(None);
        };
        let frame = std::str::from_utf8(&self.buffer[..self.buffer.len() - delimiter])?
            .replace("\r\n", "\n");
        self.buffer.clear();
        Ok(Some(frame))
    }
}

fn sse_fields(frame: &str) -> (&str, Option<String>) {
    let mut event_type = "";
    let mut data: Option<String> = None;
    for line in frame.split('\n') {
        if let Some(value) = line.strip_prefix("event:") {
            event_type = value.trim();
        } else if let Some(value) = line
            .strip_prefix("data:")
            .or_else(|| (line == "data").then_some(""))
        {
            let value = value.strip_prefix(' ').unwrap_or(value);
            match &mut data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => data = Some(value.to_owned()),
            }
        }
    }
    // Axum omits the data field entirely for `.data("")`. Only these
    // payload types permit an empty value; unnamed heartbeats stay ignored.
    if data.is_none() && matches!(event_type, "text_delta" | "reasoning") {
        data = Some(String::new());
    }
    (event_type, data)
}

pub async fn parse_sse(body: &[u8]) -> anyhow::Result<Vec<AgentEvent>> {
    anyhow::ensure!(
        body.len() <= MAX_SSE_BUFFER_BYTES,
        "daemon SSE response exceeded the buffer limit"
    );
    let mut decoder = SseDecoder::default();
    let mut events = Vec::new();
    for byte in body {
        if let Some(frame) = decoder.push(*byte)? {
            let (event_type, data) = sse_fields(&frame);
            if let Some(data) = data.filter(|_| !event_type.is_empty()) {
                events.push(parse_agent_event(event_type, &data)?);
            }
        }
    }
    Ok(events)
}

pub fn parse_agent_event(event_type: &str, data: &str) -> anyhow::Result<AgentEvent> {
    let event = match event_type {
        "text_delta" => AgentEvent::TextDelta {
            delta: data.to_string(),
        },
        "harness_draft" => AgentEvent::HarnessDraft {
            draft: serde_json::from_str(data).context("invalid harness draft event")?,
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
    let client = build_daemon_http_client();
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
    let client = build_daemon_http_client();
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
    let client = build_daemon_http_client();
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
    let client = build_daemon_http_client();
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
    let request = build_daemon_http_client()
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
        build_daemon_http_client().get(url),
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
        build_daemon_http_client().get(url),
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

pub async fn post_context_read(
    port: u16,
    auth_token: Option<&str>,
    capability: &str,
    command: &crate::runtime::context::ContextReadRequest,
) -> anyhow::Result<serde_json::Value> {
    let request = build_daemon_http_client()
        .post(format!("http://127.0.0.1:{port}/context/read"))
        .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
        .json(command);
    let response = authenticated(request, auth_token, capability)
        .send()
        .await?;
    let status = response.status();
    let value: serde_json::Value = collect_json_response(response, 8 * 1024 * 1024).await?;
    anyhow::ensure!(
        status.is_success() && value.get("ok").and_then(serde_json::Value::as_bool) == Some(true),
        "context read failed: HTTP {status}"
    );
    value
        .get("value")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("context response has no value"))
}

pub async fn post_graph_constraints(
    port: u16,
    auth_token: Option<&str>,
    capability: &str,
    run_id: &str,
    expected_revision: u64,
    constraints: &[String],
) -> anyhow::Result<crate::runtime::graph::model::GraphRun> {
    let mut url = reqwest::Url::parse(&format!("http://127.0.0.1:{port}/graph/runs/"))?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid local graph URL"))?
        .pop_if_empty()
        .push(run_id)
        .push("constraints");
    let request = build_daemon_http_client()
        .post(url)
        .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
        .json(&serde_json::json!({"expectedRevision":expected_revision,"constraints":constraints}));
    let response = authenticated(request, auth_token, capability)
        .send()
        .await?;
    let status = response.status();
    let value: serde_json::Value = collect_json_response(response, 8 * 1024 * 1024).await?;
    anyhow::ensure!(
        status.is_success() && value.get("ok").and_then(serde_json::Value::as_bool) == Some(true),
        "constraint update failed: HTTP {status}"
    );
    Ok(serde_json::from_value(
        value
            .get("run")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("constraint response has no run"))?,
    )?)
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

    #[tokio::test]
    async fn sse_empty_data_and_newlines_survive_fragmented_frames() {
        let body = b"event: text_delta\r\ndata: A\r\n\r\nevent: text_delta\ndata: \ndata: \n\nevent: text_delta\ndata: B\n\nevent: reasoning\ndata:\n\nevent: text_delta\ndata:\ndata: \ndata: C\ndata:\n\n";
        let events = parse_sse(body).await.unwrap();
        let texts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::TextDelta { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["A", "\n", "B", "\n\nC\n"]);
        assert!(matches!(&events[3], AgentEvent::Reasoning { delta } if delta.is_empty()));
        assert_eq!(texts[..3].concat(), "A\nB");
        let mut decoder = SseDecoder::default();
        let mut frames = Vec::new();
        for chunk in body.chunks(3) {
            for byte in chunk {
                if let Some(frame) = decoder.push(*byte).unwrap() {
                    frames.push(frame);
                }
            }
        }
        assert_eq!(frames.len(), events.len());
        assert_eq!(sse_fields(&frames[1]).1.as_deref(), Some("\n"));
        assert_eq!(sse_fields(": heartbeat").1, None);
        let empty_events = parse_sse(b"event: reasoning\n\nevent: text_delta\n\n: heartbeat\n\n")
            .await
            .unwrap();
        assert!(
            matches!(empty_events.as_slice(), [AgentEvent::Reasoning { delta: reasoning }, AgentEvent::TextDelta { delta: text }] if reasoning.is_empty() && text.is_empty())
        );
        let (_, runtime_json) = sse_fields("event: runtime\ndata:\ndata: {\ndata: \"sequence\":1,\ndata: \"payload\":{\"event\":\"resync_required\"}\ndata: }\ndata:");
        assert_eq!(
            DaemonClient::parse_runtime_event(&runtime_json.unwrap())
                .unwrap()
                .sequence,
            1
        );
    }

    #[test]
    fn sse_decoder_bounds_each_frame_even_when_http_chunks_are_coalesced() {
        let frame = format!(
            "event: text_delta\ndata: {}\n\n",
            "x".repeat(MAX_SSE_BUFFER_BYTES / 3)
        );
        let mut decoder = SseDecoder::default();
        let mut seen = 0;
        for _ in 0..6 {
            for byte in frame.bytes() {
                seen += usize::from(decoder.push(byte).unwrap().is_some());
                assert!(decoder.buffer.len() <= MAX_SSE_BUFFER_BYTES);
            }
        }
        assert_eq!(seen, 6);
        let mut oversized = SseDecoder::default();
        for _ in 0..MAX_SSE_BUFFER_BYTES {
            assert!(oversized.push(b'x').unwrap().is_none());
        }
        assert!(oversized.push(b'x').is_err());
        assert_eq!(oversized.buffer.len(), MAX_SSE_BUFFER_BYTES);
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
            for _ in 0..2 {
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
            }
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

    #[tokio::test]
    async fn connect_control_replaces_owned_unverified_daemon_without_sending_secrets() {
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let old_child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn old sleep");
        let old_pid = old_child.id();
        drop(miumiu_contracts::daemon::SpawnedDaemonChild::new(old_child));
        std::fs::write(&paths.pid_file, format!("{old_pid}\n")).unwrap();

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

        let replaced = Arc::new(AtomicBool::new(false));
        let replaced_srv = Arc::clone(&replaced);
        let leaked_secret = Arc::new(AtomicBool::new(false));
        let leaked_secret_srv = Arc::clone(&leaked_secret);
        let rep_pid = Arc::new(AtomicU32::new(0));
        let rep_pid_srv = Arc::clone(&rep_pid);
        let expected_root = paths.root.clone();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            loop {
                let mut socket = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => accepted.unwrap().0,
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "unexpected EOF reading request");
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&buf);
                let first_line = raw.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                let lower = raw.to_ascii_lowercase();

                let response = if !replaced_srv.load(Ordering::SeqCst) {
                    if lower.contains("x-miumiu-memory-capability")
                        || lower.contains("authorization:")
                        || path != "/health"
                    {
                        leaked_secret_srv.store(true, Ordering::SeqCst);
                    }
                    let body = serde_json::json!({
                        "status": "setup",
                        "version": "0.1.0",
                        "pid": old_pid,
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    let nonce = raw
                        .lines()
                        .skip(1)
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case(
                                    miumiu_contracts::daemon::DAEMON_HEALTH_NONCE_HEADER,
                                )
                                .then(|| v.trim().to_string())
                        });
                    let proof_header = nonce
                        .map(|nonce| {
                            let proof = miumiu_contracts::daemon::daemon_identity_proof(
                                cap,
                                DAEMON_API_VERSION,
                                &expected_root,
                                &nonce,
                            );
                            format!(
                                "{}: {proof}\r\n",
                                miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER
                            )
                        })
                        .unwrap_or_default();
                    let body = serde_json::json!({
                        "status": "ok",
                        "version": "0.1.0",
                        "pid": rep_pid_srv.load(Ordering::SeqCst),
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n{proof_header}Content-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let expected_uid = unsafe { libc::geteuid() };
        let inspect_root = paths.root.clone();
        let start_calls = AtomicUsize::new(0);
        let client = DaemonClient::connect_control_with(
            &paths,
            |pid| {
                (pid == old_pid).then(|| miumiu_contracts::daemon::LocalProcessInfo {
                    pid: old_pid,
                    uid: expected_uid,
                    exec_path: Some("/tmp/old/miumiu".to_string()),
                    args: vec![
                        "/tmp/old/miumiu".to_string(),
                        "service".to_string(),
                        "start".to_string(),
                        "--foreground".to_string(),
                    ],
                    daemon_data_root: Some(inspect_root.clone()),
                })
            },
            |p| {
                start_calls.fetch_add(1, Ordering::SeqCst);
                assert!(
                    !miumiu_contracts::daemon::is_pid_alive(old_pid),
                    "legacy daemon must be stopped before starting replacement"
                );
                let rep_child = Command::new("/bin/sleep")
                    .arg("60")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn replacement sleep");
                let new_pid = rep_child.id();
                drop(miumiu_contracts::daemon::SpawnedDaemonChild::new(rep_child));
                rep_pid.store(new_pid, Ordering::SeqCst);
                std::fs::write(&p.pid_file, format!("{new_pid}\n")).unwrap();
                replaced.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();

        assert_eq!(start_calls.load(Ordering::SeqCst), 1);
        assert!(!miumiu_contracts::daemon::is_pid_alive(old_pid));
        assert!(!leaked_secret.load(Ordering::SeqCst));
        assert_eq!(client.memory_operator_capability, cap);
        assert_eq!(client.base_url, format!("http://127.0.0.1:{port}"));

        let new_pid = rep_pid.load(Ordering::SeqCst);
        miumiu_contracts::daemon::stop_daemon_pid(
            Path::new(&paths.pid_file),
            new_pid,
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let _ = shutdown_tx.send(());
        server.await.unwrap();
    }
}
