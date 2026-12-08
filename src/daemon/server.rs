use crate::agent::types::AgentEvent;
use crate::daemon::protocol::{
    capability_matches, deserialize_double_option, ArtifactUploadQuery, ChatNewRequest, CreateProjectRequest, DaemonBootstrap, DaemonEvent,
    DaemonEventPayload, ForkSessionRequest, LimitQuery, ModelRouteRequest, ModelSummary,
    ProviderSettingsView, ProviderSummary, RhaiWorkflowSummary, SessionHistoryRequest,
    SessionHistoryResponse, SessionPageQuery, SessionSnapshot, SettingsSnapshot,
    ToolExecuteRequest, ToolExecuteResponse, UpdateProjectRequest, UpdateSessionRequest,
    UpdateSettingsRequest, UpdateSettingsResponse, WorkspaceFiles, WorkspaceFilesQuery,
    DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER,
    MEMORY_CONTENT_DIGEST_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER, MEMORY_SOURCE_RUN_HEADER,
    MEMORY_SOURCE_SESSION_HEADER, MEMORY_SOURCE_STATE_REVISION_HEADER,
};
use crate::llm::types::{ChatContentPart, ProviderId, TaskType};
use crate::memory::system::{MemoryResponse, OperatorMemoryCommand};
use crate::runtime::chat_runtime::{Runtime, SessionAgent};
use crate::runtime::graph::journal::Stored;
use crate::runtime::graph::model::{GraphRun, TemplateRef, WorkflowTemplateVersion};
use crate::runtime::graph::templates::{
    redact_public_json, resolve_template, save_template_from_run,
};
use crate::runtime::graph::{EffectResolution, GraphRunRequest, SaveTemplateRequest, TemplateSelector};
use crate::runtime::memory_record::parse_record_ref;
use crate::tools::types::{ToolInvocationContext, ToolOutcome, ToolResult};
use anyhow::Context;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures::stream::Stream;
use miumiu_contracts::daemon::{
    daemon_identity_proof, is_valid_health_nonce, DAEMON_HEALTH_NONCE_HEADER,
    DAEMON_IDENTITY_PROOF_HEADER,
};
use mmdb::native_memory::RecordRef;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

#[path = "presentation.rs"]
mod presentation;

type ChatEventStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

const SSE_HEARTBEAT_INTERVAL_SECS: u64 = 15;
const MAX_DEFAULT_JSON_BODY_BYTES: usize = 1024 * 1024;
const MAX_CHAT_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_MEMORY_OPERATOR_JSON_BYTES: usize =
    mmdb::native_memory::MAX_ARTIFACT_PASSAGE_BATCH_BYTES + 2 * 1024 * 1024;
const MAX_ARTIFACT_UPLOAD_BYTES: usize = mmdb::native_memory::MAX_ARTIFACT_SNAPSHOT_BYTES;
const DEFAULT_GRAPH_LIST_LIMIT: usize = 20;
const MAX_GRAPH_LIST_LIMIT: usize = 100;
const DEFAULT_GRAPH_EVENT_LIMIT: usize = 100;
const MAX_GRAPH_EVENT_LIMIT: usize = 500;
const DEFAULT_GRAPH_RECORD_LIMIT: usize = 256;
const MAX_GRAPH_RECORD_LIMIT: usize = 512;
const MAX_GRAPH_ID_BYTES: usize = 256;
const MAX_GRAPH_GOAL_BYTES: usize = 32 * 1024;
const MAX_GRAPH_DESCRIPTION_BYTES: usize = 32 * 1024;

#[derive(Debug)]
pub(super) struct ApiError(pub StatusCode, pub Value);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl ApiError {
    fn status(code: StatusCode, msg: impl Into<String>) -> Self {
        Self(code, json!({ "ok": false, "error": msg.into() }))
    }
    pub(super) fn bad_request(msg: impl Into<String>) -> Self {
        Self::status(StatusCode::BAD_REQUEST, msg)
    }
    fn not_found(msg: impl Into<String>) -> Self {
        Self::status(StatusCode::NOT_FOUND, msg)
    }
    fn conflict(msg: impl Into<String>) -> Self {
        Self::status(StatusCode::CONFLICT, msg)
    }
    fn internal(operation: &str, error: &anyhow::Error) -> Self {
        tracing::error!(operation, "daemon operation failed: {error}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "operation": operation, "error": sanitize_error(error) }),
        )
    }
    fn feature_unavailable(error: &anyhow::Error) -> Self {
        Self(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "ok": false, "code": "feature_unavailable", "error": sanitize_error(error) }),
        )
    }
    fn graph(operation: &str, error: &anyhow::Error) -> Self {
        let sanitized = sanitize_error(error);
        tracing::warn!(operation, error = %sanitized, "graph operator request failed");
        Self(graph_error_status(&error.to_string()), json!({ "ok": false, "error": sanitized }))
    }
}

pub(super) fn setup_error(error: &anyhow::Error) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": sanitize_error(error) }))).into_response()
}

struct OptionalJson<T>(T);

impl<S: Send + Sync, T: Default + serde::de::DeserializeOwned> FromRequest<S> for OptionalJson<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        if bytes.is_empty() {
            Ok(Self(T::default()))
        } else {
            serde_json::from_slice(&bytes)
                .map(Self)
                .map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))
        }
    }
}

#[derive(Clone)]
pub(super) struct AuthState {
    pub(super) general_token: Option<String>,
    pub(super) memory_operator_capability: String,
    pub(super) data_root: String,
}

fn requires_daemon_api_version(path: &str) -> bool {
    path.starts_with("/v1/")
        || path.starts_with("/context/")
        || path.starts_with("/memory/")
        || path.starts_with("/chat")
        || path.starts_with("/graph")
        || path.starts_with("/rhai")
        || path == "/reload"
}

/// Require the per-install capability for private control and memory routes,
/// validate versioned control requests, then apply the optional bearer token.
pub(super) async fn auth_middleware(
    State(auth): State<AuthState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = req.uri().path().to_owned();
    if path == "/health" {
        let nonce = req
            .headers()
            .get(DAEMON_HEALTH_NONCE_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|n| is_valid_health_nonce(n))
            .map(str::to_owned);
        let mut response = next.run(req).await;
        if let Some(nonce) = nonce {
            let proof = daemon_identity_proof(
                &auth.memory_operator_capability,
                DAEMON_API_VERSION,
                &auth.data_root,
                &nonce,
            );
            let _ = insert_header(response.headers_mut(), DAEMON_IDENTITY_PROOF_HEADER, &proof);
        }
        return Ok(response);
    }

    let presented = req
        .headers()
        .get(MEMORY_OPERATOR_CAPABILITY_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !capability_matches(&auth.memory_operator_capability, presented) {
        tracing::warn!(%path, "local daemon capability rejected");
        return Err(StatusCode::UNAUTHORIZED);
    }
    if requires_daemon_api_version(&path)
        && req
            .headers()
            .get(DAEMON_API_VERSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u32>().ok())
            != Some(DAEMON_API_VERSION)
    {
        return Err(StatusCode::UPGRADE_REQUIRED);
    }

    if let Some(expected) = auth.general_token.as_ref() {
        let authorized = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|t| t == expected);
        if !authorized {
            let client_ip = req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|p| p.0.ip().to_string())
                .unwrap_or_else(|| "unknown-peer".into());
            tracing::warn!(client = %client_ip, %path, "auth failure: invalid or missing bearer token");
            return Err(StatusCode::UNAUTHORIZED);
        }
    }
    Ok(next.run(req).await)
}

fn sanitize_error(err: &impl std::fmt::Display) -> String {
    sanitize_error_str(&err.to_string())
}

fn sanitize_error_str(err: &str) -> String {
    let mut out = String::with_capacity(err.len());
    let mut chars = err.chars().peekable();
    while let Some(c) = chars.next() {
        let is_path = c == '/' || (c == '~' && chars.peek() == Some(&'/'));
        if is_path {
            while let Some(&nc) = chars.peek() {
                if matches!(nc, ' ' | '\n' | '\t' | ',' | ')' | ']') {
                    break;
                }
                chars.next();
            }
            out.push_str("<path>");
        } else {
            out.push(c);
        }
    }
    let sanitized = redact_secret_tokens(&out);
    if sanitized.is_empty() {
        "internal error".to_string()
    } else {
        sanitized
    }
}

fn redact_secret_tokens(value: &str) -> String {
    let mut redact_next = false;
    value
        .split_whitespace()
        .map(|word| {
            let norm = word
                .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']'))
                .to_ascii_lowercase();
            let secret = redact_next
                || [
                    "sk-", "ghp_", "github_pat_", "xoxb-", "xoxp-", "api_key=", "apikey=",
                    "access_token=", "token=",
                ]
                .iter()
                .any(|prefix| norm.starts_with(prefix));
            redact_next = norm == "bearer" || norm.ends_with("authorization:");
            if secret { "<redacted>" } else { word }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn current_timestamp() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn validate_identifier(label: &str, value: &str) -> Result<(), ApiError> {
    if value.trim().is_empty() {
        return Err(ApiError::bad_request(format!("{label} must not be empty")));
    }
    if value.len() > MAX_GRAPH_ID_BYTES {
        return Err(ApiError::bad_request(format!(
            "{label} is {} bytes; maximum is {MAX_GRAPH_ID_BYTES}",
            value.len()
        )));
    }
    Ok(())
}

fn validate_text(label: &str, value: &str, maximum: usize) -> Result<(), ApiError> {
    if value.trim().is_empty() {
        return Err(ApiError::bad_request(format!("{label} must not be empty")));
    }
    if value.len() > maximum {
        return Err(ApiError::bad_request(format!(
            "{label} is {} bytes; maximum is {maximum}",
            value.len()
        )));
    }
    Ok(())
}

fn validate_json_object(label: &str, value: &Value) -> Result<(), ApiError> {
    value
        .is_object()
        .then_some(())
        .ok_or_else(|| ApiError::bad_request(format!("{label} must be a JSON object")))
}

fn public_json<T: Serialize>(value: &T) -> Value {
    let mut value = serde_json::to_value(value).unwrap_or(Value::Null);
    redact_public_json(&mut value, sanitize_error_str, redact_secret_tokens);
    value
}

fn stored_public_json<T: Serialize>(stored: &Stored<T>) -> Value {
    json!({ "storeRevision": stored.revision, "value": public_json(&stored.value) })
}

fn graph_run_summary_json(stored: &Stored<GraphRun>) -> Value {
    public_json(&json!({
        "storeRevision": stored.revision,
        "runId": stored.value.run_id,
        "threadId": stored.value.thread_id,
        "parentRunId": stored.value.parent_run_id,
        "template": stored.value.template,
        "activePlanRevision": stored.value.active_plan_revision,
        "status": stored.value.status,
        "stateRevision": stored.value.state_revision,
        "readyNodeIds": stored.value.ready_node_ids,
        "runningNodeId": stored.value.running_node_id,
        "replanCount": stored.value.replan_count,
        "suspension": stored.value.suspension.as_ref().map(|s| json!({
            "reason": s.reason, "nodeId": s.node_id,
        })),
        "startedAtTs": stored.value.started_at_ts,
        "updatedAtTs": stored.value.updated_at_ts,
        "completedAtTs": stored.value.completed_at_ts,
        "error": stored.value.error,
    }))
}

fn graph_error_status(message: &str) -> StatusCode {
    let message = message.to_ascii_lowercase();
    if ["unknown ", "does not exist", " is missing", "not found"]
        .iter()
        .any(|p| message.contains(p))
    {
        StatusCode::NOT_FOUND
    } else if ["planner llm request failed", "planner returned", "planner response"]
        .iter()
        .any(|p| message.contains(p))
    {
        StatusCode::BAD_GATEWAY
    } else if [
        "revision conflict", "already exists", "already promoted", "immutable", "disabled",
        "no active version", "is not suspended", "is not active", "not awaiting",
        "unresolved effect", "cannot manually suspend",
    ]
    .iter()
    .any(|p| message.contains(p))
    {
        StatusCode::CONFLICT
    } else if message.contains("not configured") {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_REQUEST
    }
}

fn empty_json_object() -> Value {
    json!({})
}

#[derive(Deserialize)]
struct ChatRequest {
    #[serde(default, rename = "inputKind", alias = "input_kind")]
    input_kind: crate::harness::inbox::InputKind,
    #[serde(default)]
    harness: crate::harness::HarnessSelection,
    #[serde(default, rename = "messageId", alias = "request_id", alias = "requestId")]
    message_id: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default, rename = "canonicalMessage")]
    canonical_message: Option<String>,
    #[serde(default, rename = "modelMessage")]
    model_message: Option<String>,
    #[serde(default)]
    attachments: Vec<crate::runtime::conversation::AttachmentRef>,
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphRunDetailQuery {
    after_event: Option<u64>,
    events_limit: Option<usize>,
    node_executions_limit: Option<usize>,
    effects_limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DynamicGraphRunRequest {
    thread_id: String,
    goal: String,
    #[serde(default = "empty_json_object")]
    inputs: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManualSuspendRequest {
    #[serde(default = "empty_json_object")]
    reason: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalResolutionRequest {
    approved: bool,
    #[serde(default = "empty_json_object")]
    payload: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EffectResolutionRequest {
    committed: bool,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    output: Option<Option<Value>>,
    #[serde(default)]
    external_receipt_id: Option<String>,
    #[serde(default)]
    retry: Option<bool>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "selector", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum TemplateInvocationSelector {
    Latest,
    Version { version: u64 },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateInvocationBody {
    thread_id: String,
    #[serde(default = "empty_json_object")]
    inputs: Value,
    #[serde(flatten)]
    selector: TemplateInvocationSelector,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventStreamQuery {
    #[serde(default)]
    harness: bool,
    session_id: Option<String>,
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CatalogQuery {
    provider: Option<String>,
}

pub struct ChatServer {
    pub port: u16,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

async fn setup_status_handler(
    State(runtime): State<Arc<Runtime>>,
) -> Json<crate::daemon::protocol::ControlStatus> {
    Json(super::setup::build_control_status(
        runtime.paths(),
        !super::setup::runtime_configuration_ready(runtime.paths()),
    ))
}

async fn setup_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<crate::daemon::protocol::SetupRequest>,
) -> Response {
    if let Err(error) = super::setup::persist_valid_choices(runtime.paths(), &request) {
        return setup_error(&error);
    }
    let reload_err = runtime.reload_llm_config(false).is_err();
    let mcp_added = request.add_cua_mcp && request.cua_path.is_some();
    Json(crate::daemon::protocol::SetupResponse {
        saved: true,
        restart_required: mcp_added || reload_err,
    })
    .into_response()
}

async fn setup_skip_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    if !super::setup::runtime_configuration_ready(runtime.paths()) {
        if let Err(error) = super::setup::persist_skip_setup(runtime.paths()) {
            return setup_error(&error);
        }
        let reload_err = runtime.reload_llm_config(false).is_err();
        return Json(crate::daemon::protocol::SetupResponse {
            saved: true,
            restart_required: reload_err,
        })
        .into_response();
    }
    Json(crate::daemon::protocol::SetupResponse {
        saved: true,
        restart_required: false,
    })
    .into_response()
}

fn build_model_summaries(runtime: &Runtime, provider: Option<ProviderId>) -> Vec<ModelSummary> {
    runtime
        .llm_registry
        .list_models(provider)
        .into_iter()
        .filter(|m| runtime.router().has_provider(m.info.provider))
        .map(|m| ModelSummary {
            selectable: runtime
                .llm_registry
                .provider(m.info.provider)
                .is_some_and(|e| e.enabled && e.is_authenticated()),
            info: m.info.clone(),
            source: m.source,
        })
        .collect()
}

pub(crate) async fn build_bootstrap(runtime: &Runtime) -> anyhow::Result<DaemonBootstrap> {
    let providers = runtime
        .llm_registry
        .list_providers()
        .into_iter()
        .filter(|p| runtime.router().has_provider(p.id))
        .map(|p| ProviderSummary {
            id: p.id,
            key_source: p.key_source.clone(),
            enabled: p.enabled,
            authenticated: p.is_authenticated(),
            model_count: p.model_count,
        })
        .collect();
    let mcp = match runtime.mcp_manager() {
        Ok(m) => m.get_statuses().await,
        Err(_) => Vec::new(),
    };
    let rhai_workflows = runtime
        .workflow_runner_if_available()
        .map(|runner| {
            runner
                .rhai_scripts()
                .iter()
                .map(|s| RhaiWorkflowSummary {
                    name: s.name.clone(),
                    path: s.path.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(DaemonBootstrap {
        api_version: DAEMON_API_VERSION,
        process_id: std::process::id(),
        bundle_name: runtime.bundle_name().to_string(),
        compiled_features: runtime.compiled_features().iter().map(|id| (*id).into()).collect(),
        data_root: runtime.paths().root.clone(),
        workspace_root: runtime.workspace_root().to_string_lossy().into_owned(),
        default_session_id: runtime.default_session().session_id().to_string(),
        feature_snapshot: runtime.feature_snapshot().clone(),
        tools: runtime.default_session().agent.tool_definitions(),
        projects: runtime.store.list_projects().await.context("list bootstrap projects")?,
        sessions: runtime.store.list_chat_sessions(100).await.context("list bootstrap sessions")?,
        tasks: Vec::new(),
        sub_agents: runtime.subagent_registry.snapshot(),
        providers,
        models: build_model_summaries(runtime, None),
        chat_route: runtime.llm_registry.route_for(TaskType::Chat),
        metrics: runtime.metrics.snapshot(),
        mcp,
        skills: runtime.skills().to_vec(),
        rhai_workflows,
    })
}

async fn bootstrap_handler(State(runtime): State<Arc<Runtime>>) -> Result<Response, ApiError> {
    let bootstrap = build_bootstrap(&runtime)
        .await
        .map_err(|e| ApiError::internal("bootstrap", &e))?;
    let mut response = Json(bootstrap).into_response();
    let _ = insert_header(
        response.headers_mut(),
        DAEMON_API_VERSION_HEADER,
        &DAEMON_API_VERSION.to_string(),
    );
    Ok(response)
}

async fn working_context_handler(
    State(runtime): State<Arc<Runtime>>,
    Path((session, run)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    validate_identifier("session", &session)?;
    validate_identifier("run", &run)?;
    runtime
        .context
        .chat_working_context(&session, &run)
        .await
        .map(Json)
        .map_err(|e| ApiError::internal("readWorkingContext", &e))
}

async fn session_snapshot_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Query(query): Query<SessionPageQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let session = runtime
        .try_create_session(&session_id)
        .await
        .map_err(|e| ApiError::graph("openSession", &e))?;
    #[cfg(feature = "feature-work")]
    if let Some(intake) = runtime.work_intake() {
        intake
            .repair_session(&session_id)
            .await
            .map_err(|e| ApiError::internal("repairWorkReceipts", &e))?;
    }
    presentation::session_page(
        session_id,
        &runtime.context,
        session.agent.tool_definitions(),
        query.cursor.as_deref(),
    )
    .await
    .map(Json)
    .map_err(|e| {
        if e.downcast_ref::<presentation::StaleSessionCursor>().is_some() {
            ApiError(
                StatusCode::CONFLICT,
                json!({ "error": "session changed during pagination; reload from the first page" }),
            )
        } else {
            ApiError::bad_request(e.to_string())
        }
    })
}

async fn open_history_session(
    runtime: &Runtime,
    session_id: &str,
    create_if_stored: bool,
) -> Result<Arc<SessionAgent>, ApiError> {
    if let Some(session) = runtime.get_session(session_id).await {
        return Ok(session);
    }
    if !create_if_stored {
        return Err(ApiError::not_found("unknown session"));
    }
    if runtime
        .store
        .get_chat_session_summary(session_id)
        .await
        .map_err(|e| ApiError::internal("loadSession", &e))?
        .is_none()
    {
        return Err(ApiError::not_found("unknown session"));
    }
    runtime
        .try_create_session(session_id)
        .await
        .map_err(|e| ApiError::internal("openSession", &e))
}

fn lock_session_history<'a>(
    session: &'a SessionAgent,
) -> Result<tokio::sync::MutexGuard<'a, ()>, ApiError> {
    session
        .try_lock_history()
        .ok_or_else(|| ApiError::conflict("session has an active turn"))
}

async fn session_clear_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let session = open_history_session(&runtime, &session_id, false).await?;
    let _guard = lock_session_history(&session)?;
    runtime
        .clear_chat_session_data(&session_id)
        .await
        .map_err(|e| ApiError::internal("clearSession", &e))?;
    session.agent.reset_history().await;
    Ok(Json(json!({ "ok": true, "sessionId": session_id })))
}

async fn session_history_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<SessionHistoryRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let session = open_history_session(&runtime, &session_id, true).await?;
    let _guard = lock_session_history(&session)?;
    match request {
        SessionHistoryRequest::Undo => {
            let turns = runtime
                .store
                .load_conversation_turns(&session_id)
                .await
                .map_err(|e| ApiError::internal("loadConversation", &e))?;
            let Some(turn) = turns.iter().rev().find(|t| {
                t.disposition == crate::runtime::conversation::ConversationDisposition::Visible
                    && t.items.iter().any(|i| {
                        matches!(
                            i.content,
                            crate::runtime::conversation::ConversationItemContent::UserMessage { .. }
                        )
                    })
            }) else {
                return Ok(Json(SessionHistoryResponse {
                    input: None,
                    removed_messages: 0,
                    compaction_requested: false,
                }));
            };
            let input = turn.items.iter().find_map(|i| match &i.content {
                crate::runtime::conversation::ConversationItemContent::UserMessage { text, .. } => {
                    Some(text.clone())
                }
                _ => None,
            });
            if !runtime
                .store
                .commit_session_undo(&session_id, &turn.run_id)
                .await
                .map_err(|e| ApiError::internal("persistUndo", &e))?
            {
                return Err(ApiError::conflict("conversation turn changed"));
            }
            let before_len = session.agent.messages().await.len();
            let window = runtime
                .context
                .restore_window(&session_id)
                .await
                .map_err(|e| ApiError::internal("restoreUndoWindow", &e))?;
            session.agent.restore_model_window(window).await;
            let after_len = session.agent.messages().await.len();
            Ok(Json(SessionHistoryResponse {
                input,
                removed_messages: usize::from(after_len < before_len),
                compaction_requested: false,
            }))
        }
        SessionHistoryRequest::Compact { keep_recent } => {
            if !(1..=1_000).contains(&keep_recent) {
                return Err(ApiError::bad_request("keepRecent must be in 1..=1000"));
            }
            let requested = runtime
                .context
                .request_compaction(&session_id)
                .await
                .map_err(|e| ApiError::internal("requestCompaction", &e))?;
            Ok(Json(SessionHistoryResponse {
                input: None,
                removed_messages: 0,
                compaction_requested: requested,
            }))
        }
        SessionHistoryRequest::TruncateFrom { run_id } => {
            let removed = runtime
                .store
                .truncate_conversation_from(&session_id, &run_id)
                .await
                .map_err(|e| {
                    let msg = e.to_string();
                    if msg.contains("not found") {
                        ApiError::not_found(msg)
                    } else {
                        ApiError::internal("truncateSession", &e)
                    }
                })?;
            let window = runtime
                .context
                .restore_window(&session_id)
                .await
                .map_err(|e| ApiError::internal("restoreTruncatedWindow", &e))?;
            session.agent.restore_model_window(window).await;
            broadcast_sessions(&runtime).await;
            Ok(Json(SessionHistoryResponse {
                input: None,
                removed_messages: removed,
                compaction_requested: false,
            }))
        }
    }
}

async fn fork_session_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    OptionalJson(request): OptionalJson<ForkSessionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let session = runtime.get_session(&session_id).await;
    let _guard = session.as_ref().map(|s| lock_session_history(s)).transpose()?;
    let summary = runtime
        .store
        .fork_session(&session_id, request.up_to_run_id.as_deref(), request.title)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("unknown session") || msg.contains("not found") {
                ApiError::not_found(msg)
            } else if msg.contains("running") {
                ApiError::conflict(msg)
            } else {
                ApiError::bad_request(msg)
            }
        })?;
    broadcast_sessions(&runtime).await;
    Ok((StatusCode::CREATED, Json(summary)))
}

async fn execute_tool_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<ToolExecuteRequest>,
) -> Result<Json<ToolExecuteResponse>, ApiError> {
    validate_identifier("operationId", &request.operation_id)?;
    let session = open_history_session(&runtime, &request.session_id, false).await?;
    let _operation_guard = session.lock_operation().await;
    session
        .sync_project_workspace_tools()
        .map_err(|e| ApiError::internal("syncWorkspaceTools", &e))?;
    execute_tool_request(&runtime, &session, request)
        .await
        .map(Json)
}

async fn execute_tool_request(
    runtime: &Runtime,
    session: &SessionAgent,
    request: ToolExecuteRequest,
) -> Result<ToolExecuteResponse, ApiError> {
    let claimed = claim_operation(runtime, "daemon.tool_operations", &request.operation_id, &request)
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    let arguments_json = serde_json::to_string(&request.input).unwrap_or_default();
    if let Some(call) = runtime
        .store
        .get_tool_call(&request.operation_id)
        .await
        .map_err(|e| ApiError::internal("loadToolOperation", &e))?
    {
        if call.session_id != request.session_id
            || call.tool_name != request.tool
            || call.arguments_json.as_deref() != Some(arguments_json.as_str())
        {
            return Err(ApiError::conflict("operationId belongs to another request"));
        }
        if call.completed_at_ts.is_none() {
            if let Some(result) = call
                .result_json
                .as_deref()
                .and_then(|v| serde_json::from_str::<ToolResult>(v).ok())
            {
                runtime
                    .store
                    .record_tool_call_end(
                        &request.operation_id,
                        call.result_json.as_deref().unwrap_or_default(),
                        result.outcome,
                        result.error.as_deref(),
                    )
                    .await
                    .map_err(|e| ApiError::internal("recoverToolCompletion", &e))?;
                return Ok(ToolExecuteResponse {
                    operation_id: request.operation_id,
                    result,
                });
            }
            let result = ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: Value::Null,
                outcome: ToolOutcome::dispatched_failure(call.effect_contract),
                error: Some("tool operation was interrupted before durable completion".into()),
            };
            complete_direct_tool(runtime, session, &request, &result)
                .await
                .map_err(|e| ApiError::internal("recordInterruptedTool", &e))?;
            return Ok(ToolExecuteResponse {
                operation_id: request.operation_id,
                result,
            });
        }
        let result = call
            .result_json
            .as_deref()
            .and_then(|v| serde_json::from_str(v).ok())
            .ok_or_else(|| {
                ApiError::conflict("tool operation completed without a replayable result")
            })?;
        return Ok(ToolExecuteResponse {
            operation_id: request.operation_id,
            result,
        });
    } else if !claimed {
        return Err(ApiError::conflict(
            "tool operation receipt is unavailable; this operationId cannot be dispatched again",
        ));
    }

    let features = session.feature_snapshot();
    let snapshot = runtime
        .tool_registry
        .snapshot(session.feature_scope(), features);
    let run = crate::runtime::run::RunContext::external(
        &request.session_id,
        &request.operation_id,
        features,
    );
    let context = ToolInvocationContext::new(session.feature_scope(), features)
        .with_run(run.clone())
        .with_invocation_id(&request.operation_id);
    let Some(tool) = snapshot.get(&request.tool) else {
        return Ok(ToolExecuteResponse {
            operation_id: request.operation_id,
            result: ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: Value::Null,
                outcome: ToolOutcome::RejectedBeforeDispatch,
                error: Some(format!(
                    "tool is not available in this feature scope: {}",
                    request.tool
                )),
            },
        });
    };
    let operation_id = request.operation_id.clone();
    runtime
        .store
        .record_tool_call_start(
            &request.session_id,
            &operation_id,
            &operation_id,
            &request.tool,
            &request.input,
            tool.effect,
            tool.memory_exposure.clone(),
            false,
        )
        .await
        .map_err(|e| ApiError::internal("recordToolStart", &e))?;
    let start = serde_json::to_value(AgentEvent::ToolStart {
        tool_name: request.tool.clone(),
        tool_call_id: operation_id.clone(),
        arguments: request.input.clone(),
        effect_contract: tool.effect,
        memory_exposure: tool.memory_exposure.clone(),
    })
    .map_err(|e| ApiError::internal("serializeDirectTool", &e.into()))?;
    runtime
        .context
        .append(
            &run,
            format!("daemon:tool:{operation_id}:call"),
            mmdb::context::HistoryKind::ToolCall {
                message_id: None,
                call_id: operation_id.clone(),
                tool_name: request.tool.clone(),
            },
            start,
        )
        .await
        .map_err(|e| ApiError::internal("recordDirectToolOriginal", &e))?;
    let result = snapshot
        .execute(&request.tool, &request.input, &context)
        .await;
    complete_direct_tool(runtime, session, &request, &result)
        .await
        .map_err(|e| ApiError::internal("recordToolEnd", &e))?;
    Ok(ToolExecuteResponse {
        operation_id,
        result,
    })
}

async fn complete_direct_tool(
    runtime: &Runtime,
    session: &SessionAgent,
    request: &ToolExecuteRequest,
    result: &ToolResult,
) -> anyhow::Result<()> {
    use mmdb::context::{HistoryKind, ToolOutcome as MmdbOutcome};
    let run = crate::runtime::run::RunContext::external(
        &request.session_id,
        &request.operation_id,
        session.feature_snapshot(),
    );
    let serialized = serde_json::to_string(result)?;
    let outcome = match result.outcome {
        ToolOutcome::Succeeded => MmdbOutcome::Succeeded,
        ToolOutcome::RejectedBeforeDispatch => MmdbOutcome::RejectedBeforeDispatch,
        ToolOutcome::FailedNoEffect => MmdbOutcome::FailedNoEffect,
        ToolOutcome::EffectUnknown => MmdbOutcome::EffectUnknown,
    };
    let end = AgentEvent::ToolEnd {
        tool_name: request.tool.clone(),
        tool_call_id: request.operation_id.clone(),
        result: serialized.clone(),
        success: result.success,
        outcome: result.outcome,
        error: result.error.clone(),
    };
    runtime
        .context
        .append_with_sources(
            &run,
            format!("daemon:tool:{}:result", request.operation_id),
            HistoryKind::ToolResult {
                call_id: request.operation_id.clone(),
                outcome,
            },
            serde_json::to_value(end)?,
            result.context_sources.clone(),
        )
        .await?;
    runtime
        .store
        .record_tool_call_end(
            &request.operation_id,
            &serialized,
            result.outcome,
            result.error.as_deref(),
        )
        .await
}

fn claim_operation(
    runtime: &Runtime,
    namespace: &str,
    operation_id: &str,
    request: &impl Serialize,
) -> anyhow::Result<bool> {
    let state = runtime.store.shared_state();
    let value = json!({
        "requestDigest": blake3::hash(&serde_json::to_vec(request)?).to_hex().to_string()
    });
    match state.apply(
        namespace,
        vec![mmdb::StateMutation::Put {
            key: operation_id.as_bytes().to_vec(),
            value: value.clone(),
            expected_revision: Some(0),
        }],
    ) {
        Ok(_) => Ok(true),
        Err(error) => {
            if let Some(previous) = state.get(namespace, operation_id)? {
                anyhow::ensure!(
                    previous.value == value,
                    "operationId belongs to another request"
                );
                Ok(false)
            } else {
                Err(error.into())
            }
        }
    }
}

async fn session_notice_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<crate::daemon::protocol::SessionNoticeRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use crate::runtime::conversation::{
        ConversationItemContent, ConversationStatus, ConversationTurnRecord,
    };
    validate_text("notice", &request.text, MAX_GRAPH_DESCRIPTION_BYTES)?;
    let session = open_history_session(&runtime, &session_id, false).await?;
    let _guard = session.lock_operation().await;
    let mut turn = ConversationTurnRecord::new(
        &session_id,
        uuid::Uuid::new_v4().to_string(),
        crate::runtime::run::RunKind::Task,
        "",
    );
    turn.status = ConversationStatus::Completed;
    turn.completed_at_ts = Some(current_timestamp());
    turn.items[0].content = ConversationItemContent::Notice {
        level: request.level,
        text: request.text,
    };
    runtime
        .store
        .upsert_conversation_turn(&turn)
        .await
        .map_err(|e| ApiError::internal("persistNotice", &e))?;
    Ok(Json(turn))
}

async fn session_command_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<crate::daemon::protocol::SessionCommandRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use crate::daemon::protocol::SessionCommand;
    use crate::runtime::conversation::{
        ConversationItemContent, ConversationItemRecord, ConversationStatus, ConversationTurnRecord,
    };
    use crate::runtime::run::RunKind;
    validate_identifier("operationId", &request.operation_id)?;
    let (kind, input, content) = match &request.command {
        SessionCommand::Shell { input } => {
            validate_text("shell input", input, MAX_GRAPH_GOAL_BYTES)?;
            let cmd = input
                .strip_prefix('!')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| {
                    ApiError::bad_request("shell input must start with ! and include a command")
                })?;
            (
                RunKind::Task,
                input.clone(),
                ConversationItemContent::Command {
                    command: cmd.to_string(),
                    output: String::new(),
                    exit_code: None,
                },
            )
        }
        SessionCommand::Workflow { name } => {
            validate_identifier("workflow name", name)?;
            (
                RunKind::Workflow,
                format!("/workflow {name}"),
                ConversationItemContent::Workflow {
                    name: name.clone(),
                    output: Value::Null,
                },
            )
        }
        SessionCommand::GraphSnapshot { run_id, input } => {
            validate_identifier("graph run", run_id)?;
            validate_text("input", input, MAX_GRAPH_GOAL_BYTES)?;
            (
                RunKind::Workflow,
                input.clone(),
                ConversationItemContent::Workflow {
                    name: "Graph workflow".into(),
                    output: Value::Null,
                },
            )
        }
    };
    let session = open_history_session(&runtime, &session_id, false).await?;
    let _guard = lock_session_history(&session)?;
    let claimed = claim_operation(
        &runtime,
        "daemon.session_commands",
        &request.operation_id,
        &json!({ "sessionId": session_id, "command": request.command }),
    )
    .map_err(|e| ApiError::conflict(e.to_string()))?;
    match runtime
        .store
        .get_conversation_turn(&session_id, &request.operation_id)
        .await
        .map_err(|e| ApiError::internal("readSessionCommand", &e))?
    {
        Some(turn) => {
            if turn.run_kind != kind
                || !turn.items.iter().any(|i| matches!(&i.content, ConversationItemContent::UserMessage { text, .. } if text == &input))
            {
                return Err(ApiError::conflict("operationId belongs to another command"));
            }
            if matches!(
                turn.status,
                ConversationStatus::Running | ConversationStatus::Interrupted
            ) {
                return Err(ApiError::conflict(
                    "command has no durable completion; inspect its operation receipt before retrying",
                ));
            }
            return Ok(Json(turn));
        }
        None if !claimed => {
            return Err(ApiError::conflict(
                "command original is unavailable; this operationId cannot be dispatched again",
            ));
        }
        None => {}
    }
    let mut turn = ConversationTurnRecord::new(&session_id, &request.operation_id, kind, input);
    turn.items.push(ConversationItemRecord {
        source: None,
        item_id: format!("{}:1", request.operation_id),
        sequence: 1,
        revision: 1,
        status: ConversationStatus::Running,
        started_at_ts: turn.started_at_ts,
        completed_at_ts: None,
        content,
    });
    runtime
        .store
        .upsert_conversation_turn(&turn)
        .await
        .map_err(|e| ApiError::internal("claimSessionCommand", &e))?;

    let execution: anyhow::Result<()> = async {
        match &request.command {
            SessionCommand::Shell { input } => {
                let response = execute_tool_request(
                    &runtime,
                    &session,
                    ToolExecuteRequest {
                        operation_id: request.operation_id.clone(),
                        session_id: session_id.clone(),
                        tool: "shell".to_string(),
                        input: json!({ "command": input[1..].trim() }),
                    },
                )
                .await
                .map_err(|ApiError(status, _)| {
                    anyhow::anyhow!(
                        "tool operation returned HTTP {status}; inspect its operation receipt"
                    )
                })?;
                if let ConversationItemContent::Command {
                    output, exit_code, ..
                } = &mut turn.items[1].content
                {
                    *output = [
                        response.result.output["stdout"].as_str().unwrap_or_default(),
                        response.result.output["stderr"].as_str().unwrap_or_default(),
                    ]
                    .join("\n");
                    *exit_code = response.result.output["exit_code"].as_i64();
                }
                anyhow::ensure!(
                    response.result.success,
                    "{}",
                    response
                        .result
                        .error
                        .unwrap_or_else(|| "shell command failed".to_string())
                );
                anyhow::ensure!(
                    response.result.output["success"].as_bool().unwrap_or(false),
                    "{}",
                    response.result.output["exit_code"]
                        .as_i64()
                        .map(|code| format!("exited with code {code}"))
                        .unwrap_or_else(|| "ended without an exit code".to_string())
                );
            }
            SessionCommand::Workflow { name } => {
                let output = runtime.workflow_runner()?.run_rhai(name).await?;
                if let ConversationItemContent::Workflow { output: stored, .. } =
                    &mut turn.items[1].content
                {
                    *stored = output;
                }
            }
            SessionCommand::GraphSnapshot { run_id, .. } => {
                let value = graph_run_detail(
                    &runtime,
                    run_id,
                    GraphRunDetailQuery {
                        after_event: None,
                        events_limit: Some(50),
                        node_executions_limit: Some(50),
                        effects_limit: Some(50),
                    },
                )
                .map_err(|ApiError(status, _)| {
                    anyhow::anyhow!("graph snapshot returned HTTP {status}")
                })?;
                if let ConversationItemContent::Workflow { output, .. } = &mut turn.items[1].content
                {
                    *output = value;
                }
            }
        }
        Ok(())
    }
    .await;

    let now = current_timestamp();
    turn.status = if execution.is_ok() {
        ConversationStatus::Completed
    } else {
        ConversationStatus::Failed
    };
    turn.error = execution.err().map(|e| sanitize_error(&e));
    turn.completed_at_ts = Some(now);
    turn.items[1].status = turn.status;
    turn.items[1].revision += 1;
    turn.items[1].completed_at_ts = Some(now);
    runtime
        .store
        .upsert_conversation_turn(&turn)
        .await
        .map_err(|e| ApiError::internal("completeSessionCommand", &e))?;
    Ok(Json(turn))
}

async fn tool_call_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(tool_call_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    runtime
        .store
        .get_tool_call(&tool_call_id)
        .await
        .map_err(|e| ApiError::internal("getToolCall", &e))?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("unknown tool call"))
}

async fn recent_logs_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<LimitQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let limit = query.limit.unwrap_or(20).min(1_000);
    let turns = runtime
        .store
        .list_recent_turns(limit)
        .await
        .map_err(|e| ApiError::internal("listTurns", &e))?;
    let tools = runtime
        .store
        .list_recent_tool_calls(limit)
        .await
        .map_err(|e| ApiError::internal("listToolCalls", &e))?;
    Ok(Json(super::protocol::RecentLogs { turns, tools }))
}

async fn catalog_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<CatalogQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let provider = match query.provider {
        Some(p) => Some(
            ProviderId::from_route_name(&p)
                .ok_or_else(|| ApiError::bad_request(format!("unknown provider `{p}`")))?,
        ),
        None => None,
    };
    Ok(Json(json!({ "models": build_model_summaries(&runtime, provider) })))
}

async fn catalog_refresh_handler(
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    crate::llm::catalog::refresh::refresh(runtime.paths())
        .await
        .map(|s| Json(json!({ "ok": true, "summary": s })))
        .map_err(|e| ApiError::internal("catalogRefresh", &e))
}

async fn catalog_diff_handler(
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    crate::llm::catalog::refresh::diff(runtime.paths())
        .await
        .map(|s| Json(json!({ "ok": true, "summary": s })))
        .map_err(|e| ApiError::internal("catalogDiff", &e))
}

async fn catalog_reset_handler(
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    crate::llm::catalog::refresh::reset(runtime.paths())
        .map(|()| Json(json!({ "ok": true })))
        .map_err(|e| ApiError::internal("catalogReset", &e))
}

async fn plugins_handler(
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    let config = crate::runtime::config::load_plugins_config(runtime.paths())
        .map_err(|e| ApiError::internal("loadPluginConfig", &anyhow::Error::new(e)))?;
    let config_dir = std::path::Path::new(&runtime.paths().config)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let report = crate::plugins::inspect_plugin_paths(
        &config.paths,
        config_dir,
        std::path::Path::new(&runtime.paths().plugins_data_dir),
    );
    Ok(Json(json!({
        "plugins": report.plugins,
        "diagnostics": report.diagnostics,
    })))
}

async fn broadcast_projects(runtime: &Runtime) {
    if let Ok(projects) = runtime.store.list_projects().await {
        runtime.emit_control_event(DaemonEventPayload::ProjectsChanged(projects));
    }
}

async fn broadcast_sessions(runtime: &Runtime) {
    if let Ok(sessions) = runtime.store.list_chat_sessions(100).await {
        runtime.emit_control_event(DaemonEventPayload::SessionsChanged(sessions));
    }
}

async fn list_projects_handler(
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    runtime
        .store
        .list_projects()
        .await
        .map(|projects| Json(json!({ "projects": projects })))
        .map_err(|e| ApiError::internal("listProjects", &e))
}

async fn create_project_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<CreateProjectRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let project = runtime
        .store
        .create_project(&request.name, request.workspace_root, request.instructions)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    broadcast_projects(&runtime).await;
    Ok((StatusCode::CREATED, Json(project)))
}

async fn update_project_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let project = runtime
        .store
        .update_project(
            &project_id,
            request.name,
            request.workspace_root,
            request.instructions,
        )
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("unknown project"))?;
    broadcast_projects(&runtime).await;
    Ok(Json(project))
}

async fn delete_project_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(project_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    if !runtime
        .store
        .delete_project(&project_id)
        .await
        .map_err(|e| ApiError::internal("deleteProject", &e))?
    {
        return Err(ApiError::not_found("unknown project"));
    }
    broadcast_projects(&runtime).await;
    broadcast_sessions(&runtime).await;
    Ok(Json(json!({ "ok": true, "deleted": true })))
}

async fn update_session_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<UpdateSessionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let summary = runtime
        .store
        .update_session_metadata(&session_id, request.title, request.project_id)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("persistent work") {
                ApiError::conflict(msg)
            } else {
                ApiError::bad_request(msg)
            }
        })?
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    broadcast_sessions(&runtime).await;
    Ok(Json(summary))
}

async fn delete_session_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let session = runtime.get_session(&session_id).await;
    let _guard = session.as_ref().map(|s| lock_session_history(s)).transpose()?;
    if !runtime
        .store
        .delete_session(&session_id)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("persistent work") {
                ApiError::conflict(msg)
            } else {
                ApiError::internal("deleteSession", &e)
            }
        })?
    {
        return Err(ApiError::not_found("unknown session"));
    }
    runtime.drop_session(&session_id).await;
    broadcast_sessions(&runtime).await;
    Ok(Json(json!({ "ok": true, "deleted": true })))
}

async fn workspace_files_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<WorkspaceFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    fn collect(root: &std::path::Path, dir: &std::path::Path, depth: usize, out: &mut Vec<String>) {
        if depth > 16 || out.len() >= 5_000 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            } else if ft.is_dir()
                && !matches!(name.as_str(), "target" | "node_modules" | "dist" | "build" | "coverage")
            {
                dirs.push(path);
            }
        }
        dirs.sort();
        for dir in dirs {
            collect(root, &dir, depth + 1, out);
        }
    }

    let root = if let Some(pid) = query.project_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        runtime
            .store
            .get_project(pid)
            .await
            .map_err(|e| ApiError::internal("loadProjectWorkspace", &e))?
            .ok_or_else(|| ApiError::not_found("unknown project"))?
            .workspace_root
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| runtime.workspace_root().to_path_buf())
    } else if let Some(sid) = query.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        runtime
            .store
            .session_project_sync(sid)
            .map_err(|e| ApiError::internal("loadSessionWorkspace", &e))?
            .and_then(|p| p.workspace_root)
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| runtime.workspace_root().to_path_buf())
    } else {
        runtime.workspace_root().to_path_buf()
    };

    let mut files = Vec::new();
    collect(&root, &root, 0, &mut files);
    files.sort();
    files.dedup();
    if let Some(filter) = query.query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let needle = filter.to_lowercase();
        files.retain(|f| f.to_lowercase().contains(&needle));
    }
    if let Some(limit) = query.limit {
        files.truncate(limit.min(5_000));
    }
    Ok(Json(WorkspaceFiles { files }))
}

async fn set_chat_route_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<ModelRouteRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let provider = ProviderId::from_route_name(&request.provider)
        .ok_or_else(|| ApiError::bad_request(format!("unknown provider `{}`", request.provider)))?;
    if !runtime.router().has_provider(provider) {
        return Err(ApiError::bad_request(format!(
            "provider `{provider}` has no adapter in this runtime"
        )));
    }
    runtime
        .llm_registry
        .set_chat_route(&request.provider, &request.model, request.reasoning_effort)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let route = runtime.llm_registry.route_for(TaskType::Chat);
    Ok(Json(json!({ "ok": true, "route": route })))
}

fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.len() >= 10 {
        let suffix: String = trimmed
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("••••{suffix}")
    } else {
        "••••".to_string()
    }
}

fn build_settings_snapshot(runtime: &Runtime) -> SettingsSnapshot {
    let raw_disk = std::fs::read_to_string(&runtime.paths().config)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let appearance = super::setup::read_configured_appearance(runtime.paths());
    let workspace_root = raw_disk
        .as_ref()
        .and_then(|v| v.get("workspaceRoot").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| runtime.workspace_root().to_string_lossy().into_owned());
    let llm_cfg = raw_disk
        .as_ref()
        .and_then(|v| crate::runtime::config::load_llm_config(v).ok());
    let chat_route = llm_cfg
        .as_ref()
        .and_then(|cfg| cfg.routing.get(&TaskType::Chat).cloned())
        .or_else(|| runtime.llm_registry.route_for(TaskType::Chat));

    let providers = super::setup::setup_providers()
        .iter()
        .map(|pid| {
            let id_str = pid.as_route_name();
            let meta = pid.meta();
            let disk_provider = llm_cfg.as_ref().and_then(|cfg| cfg.providers.get(id_str));
            let live = runtime.llm_registry.provider(*pid);
            let base_url = disk_provider
                .and_then(|p| p.base_url.clone())
                .or_else(|| live.as_ref().and_then(|l| l.base_url.clone()));
            let config_key = disk_provider
                .and_then(|p| p.api_key.as_ref().map(|s| s.expose().to_string()))
                .filter(|s| !s.trim().is_empty());
            let enabled = llm_cfg.as_ref().map_or_else(
                || live.as_ref().is_some_and(|l| l.enabled),
                |cfg| {
                    cfg.enabled_providers.as_ref().is_none_or(|a| a.contains(pid))
                        && !cfg.disabled_providers.contains(pid)
                },
            );
            let has_api_key =
                config_key.is_some() || live.as_ref().is_some_and(|l| l.is_authenticated());
            let key_source = if config_key.is_some() {
                crate::llm::registry::KeySource::Config
            } else {
                live.map_or(crate::llm::registry::KeySource::None, |l| l.key_source)
            };
            ProviderSettingsView {
                id: id_str.to_string(),
                label: meta.label.to_string(),
                uses_subscription: pid.uses_subscription(),
                default_base_url: meta.default_base_url.to_string(),
                default_model: crate::transport::setup::default_model_for(*pid).to_string(),
                base_url,
                has_api_key,
                api_key_masked: config_key.as_deref().map(mask_api_key),
                enabled,
                authenticated: has_api_key,
                key_source,
            }
        })
        .collect();

    SettingsSnapshot {
        appearance,
        workspace_root,
        chat_route,
        providers,
        data_root: runtime.paths().root.clone(),
    }
}

async fn settings_get_handler(State(runtime): State<Arc<Runtime>>) -> Json<SettingsSnapshot> {
    Json(build_settings_snapshot(&runtime))
}

fn first_authenticated_patched_provider(
    llm: &serde_json::Map<String, Value>,
    normalized_providers: &[(ProviderId, crate::daemon::protocol::ProviderSettingsPatch)],
) -> Option<ProviderId> {
    let cfg = serde_json::from_value::<crate::llm::types::LlmConfig>(Value::Object(llm.clone()))
        .ok();
    for (pid, _) in normalized_providers {
        let key = pid.as_route_name();
        if cfg.as_ref().is_some_and(|c| {
            c.disabled_providers.contains(pid)
                || c.enabled_providers.as_ref().is_some_and(|a| !a.contains(pid))
        }) {
            continue;
        }
        let provider_entry = llm.get("providers").and_then(Value::as_object).and_then(|map| {
            map.get(key).or_else(|| match pid {
                ProviderId::Custom => map.get("openai-responses"),
                ProviderId::ZAiAnthropic => map.get("zai_anthropic"),
                _ => None,
            })
        });
        if *pid == ProviderId::Custom
            && !provider_entry
                .and_then(|v| v.get("baseUrl").and_then(Value::as_str))
                .is_some_and(|s| !s.trim().is_empty())
        {
            continue;
        }
        if pid.uses_subscription() {
            if crate::llm::codex::status().chatgpt_logged_in {
                return Some(*pid);
            }
            continue;
        }
        let has_config_key = provider_entry
            .and_then(|v| v.get("apiKey").and_then(Value::as_str))
            .is_some_and(|s| !s.trim().is_empty());
        let has_env_key = pid
            .api_key_env_var()
            .into_iter()
            .chain(pid.api_key_env_var_aliases().iter().copied())
            .any(|name| std::env::var(name).is_ok_and(|v| !v.is_empty()));
        if has_config_key || has_env_key {
            return Some(*pid);
        }
    }
    None
}

fn normalized_route_provider(route: &Value) -> Option<String> {
    route
        .get("provider")
        .and_then(Value::as_str)
        .and_then(ProviderId::from_route_name)
        .map(|pid| pid.as_route_name().to_string())
}

fn route_chain_within_allowed(route: &Value, allowed: &HashSet<String>) -> bool {
    let Some(provider) = normalized_route_provider(route) else {
        return false;
    };
    allowed.contains(&provider)
        && match route.get("fallback") {
            Some(fallback) if !fallback.is_null() => route_chain_within_allowed(fallback, allowed),
            _ => true,
        }
}

fn prune_disallowed_fallback(route: &mut Value, allowed: &HashSet<String>) {
    let Some(obj) = route.as_object_mut() else {
        return;
    };
    let should_remove = obj
        .get("fallback")
        .is_some_and(|f| !f.is_null() && !normalized_route_provider(f).is_some_and(|p| allowed.contains(&p)));
    if should_remove {
        obj.remove("fallback");
    } else if let Some(fallback) = obj.get_mut("fallback").filter(|v| !v.is_null()) {
        prune_disallowed_fallback(fallback, allowed);
    }
}

fn apply_chat_route_update(
    llm: &mut serde_json::Map<String, Value>,
    has_existing_routes: bool,
    route: &ModelRouteRequest,
) -> anyhow::Result<()> {
    let canonical_provider = ProviderId::from_route_name(&route.provider)
        .map(|p| p.as_route_name().to_string())
        .unwrap_or_else(|| route.provider.clone());
    let model_id = route.model.trim().to_string();
    let trusted_providers: HashSet<String> =
        serde_json::from_value::<crate::llm::types::LlmConfig>(Value::Object(llm.clone()))
            .map(|c| {
                c.memory_inference
                    .trusted_providers
                    .into_iter()
                    .map(|p| p.as_route_name().to_string())
                    .collect()
            })
            .unwrap_or_default();

    let routing = super::setup::ensure_obj(llm, "routing", "llm.routing")?;
    let old_chat_provider = routing.get("chat").and_then(normalized_route_provider);
    {
        let chat = super::setup::ensure_obj(routing, "chat", "llm.routing.chat")?;
        chat.insert("provider".into(), json!(canonical_provider));
        chat.insert("model".into(), json!(model_id));
        match route.reasoning_effort {
            Some(effort) => {
                chat.insert("reasoningEffort".into(), json!(effort));
            }
            None => {
                chat.remove("reasoningEffort");
            }
        }
    }

    let mut old_allowed = trusted_providers.clone();
    if let Some(prev) = &old_chat_provider {
        old_allowed.insert(prev.clone());
    }
    let mut new_allowed = trusted_providers;
    new_allowed.insert(canonical_provider.clone());

    if !has_existing_routes || !routing.contains_key("general") {
        routing.insert(
            "general".into(),
            json!({ "provider": canonical_provider, "model": model_id }),
        );
    }
    for task in ["memory_dream", "memory_lawyer"] {
        if !has_existing_routes || !routing.contains_key(task) {
            routing.insert(
                task.into(),
                json!({ "provider": canonical_provider, "model": model_id }),
            );
            continue;
        }
        if old_chat_provider.as_deref() == Some(canonical_provider.as_str()) {
            continue;
        }
        if let Some(existing) = routing.get_mut(task) {
            if route_chain_within_allowed(existing, &old_allowed)
                && !route_chain_within_allowed(existing, &new_allowed)
            {
                if normalized_route_provider(existing).is_some_and(|p| new_allowed.contains(&p)) {
                    prune_disallowed_fallback(existing, &new_allowed);
                } else {
                    *existing = json!({ "provider": canonical_provider, "model": model_id });
                }
            }
        }
    }
    Ok(())
}

async fn settings_update_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<UpdateSettingsRequest>,
) -> Response {
    if let Some(ref appearance) = request.appearance {
        if !matches!(appearance.as_str(), "system" | "light" | "dark") {
            return ApiError::bad_request(format!(
                "appearance must be 'system', 'light', or 'dark', got '{appearance}'"
            ))
            .into_response();
        }
    }
    let validated_workspace = match &request.workspace_root {
        Some(Some(root)) => match crate::runtime::config::validate_workspace_root(root) {
            Ok(canonical) => Some(Some(canonical)),
            Err(error) => return ApiError::bad_request(error.to_string()).into_response(),
        },
        Some(None) => Some(None),
        None => None,
    };
    let allowed_providers = super::setup::setup_providers();
    let mut normalized_providers = Vec::new();
    for (raw_id, patch) in &request.providers {
        let Some(pid) = ProviderId::from_route_name(raw_id) else {
            return ApiError::bad_request(format!("unknown provider `{raw_id}`")).into_response();
        };
        if !allowed_providers.contains(&pid) {
            return ApiError::bad_request(format!(
                "provider `{raw_id}` is not compiled in this bundle"
            ))
            .into_response();
        }
        normalized_providers.push((pid, patch.clone()));
    }
    normalized_providers.sort_by_key(|(pid, patch)| {
        let supplied_key = patch.api_key.as_deref().is_some_and(|s| !s.trim().is_empty());
        (!supplied_key, pid.as_route_name())
    });
    if let Some(ref route) = request.chat_route {
        let Some(pid) = ProviderId::from_route_name(&route.provider) else {
            return ApiError::bad_request(format!("unknown provider `{}`", route.provider))
                .into_response();
        };
        if !allowed_providers.contains(&pid) {
            return ApiError::bad_request(format!(
                "provider `{}` is not compiled in this bundle",
                route.provider
            ))
            .into_response();
        }
        if route.model.trim().is_empty() {
            return ApiError::bad_request("chatRoute.model must not be empty").into_response();
        }
    }

    let providers_changed = !normalized_providers.is_empty();
    let mut workspace_changed = false;
    let runtime_root = runtime.workspace_root().to_path_buf();
    let persist_result = super::setup::update_config_json(runtime.paths(), true, |root, _| {
        if let Some(ref appearance) = request.appearance {
            let desktop = super::setup::ensure_obj(root, "desktop", "desktop configuration")?;
            desktop.insert("appearance".into(), json!(appearance));
        }
        if let Some(ref target) = validated_workspace {
            match target {
                Some(canonical) => {
                    workspace_changed = canonical.as_path() != runtime_root.as_path();
                    root.insert("workspaceRoot".into(), json!(canonical.to_string_lossy().into_owned()));
                }
                None => {
                    workspace_changed = root
                        .remove("workspaceRoot")
                        .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
                        .unwrap_or(false);
                }
            }
        }
        if providers_changed || request.chat_route.is_some() {
            let llm = super::setup::ensure_obj(root, "llm", "llm configuration")?;
            if providers_changed {
                {
                    let providers = super::setup::ensure_obj(llm, "providers", "llm.providers")?;
                    for (pid, patch) in &normalized_providers {
                        let entry = super::setup::ensure_obj(
                            providers,
                            pid.as_route_name(),
                            "provider entry",
                        )?;
                        if !pid.uses_subscription() {
                            if patch.clear_api_key {
                                entry.remove("apiKey");
                            } else if let Some(trimmed) = patch
                                .api_key
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                entry.insert("apiKey".into(), json!(trimmed));
                            }
                            if let Some(ref base_url) = patch.base_url {
                                match base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    Some(url) => {
                                        entry.insert("baseUrl".into(), json!(url));
                                    }
                                    None => {
                                        entry.remove("baseUrl");
                                    }
                                }
                            }
                        }
                    }
                }
                for (pid, patch) in &normalized_providers {
                    let key = pid.as_route_name();
                    if let Some(enabled) = patch.enabled {
                        if let Some(Value::Array(disabled)) = llm.get_mut("disabled_providers") {
                            disabled.retain(|v| v.as_str() != Some(key));
                            if !enabled {
                                disabled.push(json!(key));
                            }
                        } else if !enabled {
                            llm.insert("disabled_providers".into(), json!([key]));
                        }
                        if let Some(Value::Array(allow)) = llm.get_mut("enabled_providers") {
                            allow.retain(|v| v.as_str() != Some(key));
                            if enabled {
                                allow.push(json!(key));
                            }
                        }
                    }
                }
            }
            let has_existing_routes = llm
                .get("routing")
                .and_then(Value::as_object)
                .is_some_and(|r| !r.is_empty());
            if let Some(ref route) = request.chat_route {
                apply_chat_route_update(llm, has_existing_routes, route)?;
            } else if providers_changed && !has_existing_routes {
                if let Some(pid) = first_authenticated_patched_provider(llm, &normalized_providers)
                {
                    let model_id = crate::transport::setup::default_model_for(pid);
                    let routing = super::setup::ensure_obj(llm, "routing", "llm.routing")?;
                    for task in ["chat", "memory_dream", "memory_lawyer", "general"] {
                        routing.insert(
                            task.into(),
                            json!({ "provider": pid.as_route_name(), "model": model_id }),
                        );
                    }
                }
            }
        }
        Ok(())
    });

    if let Err(error) = persist_result {
        return setup_error(&error);
    }

    let mut restart_required = workspace_changed;
    if (providers_changed || request.chat_route.is_some())
        && runtime
            .reload_llm_config(request.chat_route.is_none())
            .is_err()
    {
        restart_required = true;
    }

    Json(UpdateSettingsResponse {
        saved: true,
        restart_required,
        settings: build_settings_snapshot(&runtime),
    })
    .into_response()
}

enum BroadcastStep {
    Emit(DaemonEventPayload),
    Skip,
    Closed,
}

fn map_broadcast<T>(
    res: Result<T, tokio::sync::broadcast::error::RecvError>,
    map: impl FnOnce(T) -> Option<DaemonEventPayload>,
) -> BroadcastStep {
    match res {
        Ok(value) => map(value).map_or(BroadcastStep::Skip, BroadcastStep::Emit),
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
            BroadcastStep::Emit(DaemonEventPayload::ResyncRequired)
        }
        Err(tokio::sync::broadcast::error::RecvError::Closed) => BroadcastStep::Closed,
    }
}

async fn event_stream_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<EventStreamQuery>,
) -> Result<impl IntoResponse, ApiError> {
    if query.scope.as_deref().is_some_and(|s| s != "chat") {
        return Err(ApiError::bad_request("unknown event scope"));
    }
    let session_id = query
        .session_id
        .ok_or_else(|| ApiError::bad_request("chat events require sessionId"))?;
    let session = runtime
        .try_create_session(&session_id)
        .await
        .map_err(|e| ApiError::internal("openEventSession", &e))?;
    let mut conversation = session.subscribe_conversation();
    let mut presentations = runtime.context.subscribe_presentations();
    let mut sub_agents = runtime.subagent_registry.subscribe();
    let mut control = runtime.subscribe_control_events();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(128);
    let owner = runtime.clone();
    runtime
        .spawn_tracked(async move {
            let _session_guard = session;
            let mut sequence = 0_u64;
            let initial = DaemonEvent {
                sequence,
                payload: DaemonEventPayload::ResyncRequired,
            };
            if tx
                .send(Ok(Event::default().event("runtime").data(
                    serde_json::to_string(&initial).unwrap_or_default(),
                )))
                .await
                .is_err()
            {
                return;
            }
            let mut refresh = tokio::time::interval(Duration::from_secs(1));
            refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut previous = None;
            loop {
                let step = tokio::select! {
                    _ = refresh.tick(), if query.harness => {
                        let Ok(view) = super::harness::current_session(&owner, _session_guard.session_id())
                            .map_err(|error| tracing::warn!(%error, "reading session harness projection")) else {
                            break;
                        };
                        let token = (
                            view.draft.as_ref().map(|d| d.live_sequence),
                            view.preference.clone(),
                            view.latest.as_ref().map(|v| (v.run_id.clone(), v.cursor)),
                            view.queued_request.as_ref().map(|r| r.sequence),
                        );
                        if previous.as_ref() == Some(&token) { continue; }
                        previous = Some(token);
                        BroadcastStep::Emit(DaemonEventPayload::HarnessChanged(view))
                    }
                    _ = tx.closed() => break,
                    e = conversation.recv() => map_broadcast(e, |v| Some(DaemonEventPayload::Conversation(v))),
                    e = presentations.recv() => map_broadcast(e, |v| (v.session_id() == _session_guard.session_id()).then_some(DaemonEventPayload::Conversation(v))),
                    e = sub_agents.recv() => map_broadcast(e, |v| Some(DaemonEventPayload::SubAgent(v))),
                    e = control.recv() => map_broadcast(e, Some),
                };
                let payload = match step {
                    BroadcastStep::Emit(p) => p,
                    BroadcastStep::Skip => continue,
                    BroadcastStep::Closed => break,
                };
                sequence = sequence.saturating_add(1);
                let event = presentation::runtime_event(sequence, payload);
                let Ok(data) = serde_json::to_string(&event) else { continue };
                if tx.send(Ok(Event::default().event("runtime").data(data))).await.is_err() {
                    break;
                }
            }
        })
        .await;
    Ok(Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx)))
}

async fn health_handler(State(runtime): State<Arc<Runtime>>) -> Json<Value> {
    let mcp_statuses = match runtime.mcp_manager() {
        Ok(m) => m.get_statuses().await,
        Err(_) => Vec::new(),
    };
    let mcp: Vec<Value> = mcp_statuses
        .iter()
        .map(|s| {
            json!({
                "name": s.server_name,
                "connected": s.connected,
                "tools": s.tool_count,
                "error": s.error.as_deref().map(sanitize_error_str),
            })
        })
        .collect();
    let session_count = runtime.session_count().await;
    let metrics = runtime.metrics.snapshot();
    let features = runtime
        .feature_snapshot()
        .grants
        .values()
        .map(|g| g.feature.as_str())
        .collect::<Vec<_>>();
    Json(json!({
        "status": "ok",
        "uptimeSecs": metrics.uptime_secs,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "bundle": runtime.bundle_name(),
        "featureProfile": {
            "id": runtime.feature_snapshot().profile_id.as_str(),
            "revision": runtime.feature_snapshot().profile_revision,
            "digest": runtime.feature_snapshot().digest.as_str(),
            "features": features,
        },
        "sessions": { "total": session_count + 1, "named": session_count },
        "turns": { "active": metrics.active_turns, "processed": metrics.turns_processed },
        "mcp": mcp,
    }))
}

async fn reload_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    match runtime.reload_config().await {
        Ok(result) => Json(result).into_response(),
        Err(e) => {
            tracing::error!("/reload failed: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "status": "error", "error": sanitize_error(&e) })),
            )
                .into_response()
        }
    }
}

async fn chat_new_handler(
    State(runtime): State<Arc<Runtime>>,
    OptionalJson(request): OptionalJson<ChatNewRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if let Some(pid) = request
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if runtime
            .store
            .get_project(pid)
            .await
            .map_err(|e| ApiError::internal("loadProjectForSession", &e))?
            .is_none()
        {
            return Err(ApiError::bad_request(format!("unknown project `{pid}`")));
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    runtime.try_create_session(&id).await.map_err(|e| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "ok": false, "code": "session_capacity", "error": sanitize_error(&e) }),
        )
    })?;
    let summary = runtime
        .store
        .create_session_metadata(&id, "chat", request.title, request.project_id)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    broadcast_sessions(&runtime).await;
    Ok(Json(json!({ "ok": true, "sessionId": id, "session": summary })))
}

fn ensure_json_memory_command(command: &OperatorMemoryCommand) -> Result<(), ApiError> {
    if matches!(
        command,
        OperatorMemoryCommand::ImportArtifactSnapshot { .. }
            | OperatorMemoryCommand::MaterializeArtifactSnapshot { .. }
            | OperatorMemoryCommand::ResolveEvidenceSource { .. }
    ) {
        return Err(ApiError::bad_request(
            "exact memory bytes require the dedicated streaming API",
        ));
    }
    Ok(())
}

async fn memory_operator_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(command): Json<OperatorMemoryCommand>,
) -> Result<impl IntoResponse, ApiError> {
    ensure_json_memory_command(&command)?;
    runtime
        .execute_operator_memory(command)
        .await
        .map(Json)
        .map_err(|e| ApiError::conflict(sanitize_error(&e)))
}

async fn artifact_snapshot_upload_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<ArtifactUploadQuery>,
    body: Body,
) -> Result<impl IntoResponse, ApiError> {
    let collection_id = match parse_record_ref(&query.collection_id) {
        Ok(RecordRef::ArtifactCollection(id)) => id,
        _ => return Err(ApiError::bad_request("collectionId must use artifact-collection:<ulid>")),
    };
    if query.media_type.trim().is_empty() || query.media_type.len() > 512 {
        return Err(ApiError::bad_request("invalid mediaType"));
    }
    let bytes = axum::body::to_bytes(body, MAX_ARTIFACT_UPLOAD_BYTES)
        .await
        .map_err(|e| ApiError::status(StatusCode::PAYLOAD_TOO_LARGE, sanitize_error(&e)))?
        .to_vec();
    if bytes.is_empty() {
        return Err(ApiError::bad_request("artifact snapshot body must not be empty"));
    }
    runtime
        .execute_operator_memory(OperatorMemoryCommand::ImportArtifactSnapshot {
            operation_id: query.operation_id,
            collection_id,
            expected_collection_revision: query.expected_collection_revision,
            observed_at_ms: query.observed_at_ms,
            media_type: query.media_type,
            bytes,
        })
        .await
        .map(Json)
        .map_err(|e| ApiError::conflict(sanitize_error(&e)))
}

fn binary_memory_response(
    bytes: Vec<u8>,
    media_type: &str,
    extra: &[(&str, &str)],
) -> Result<Response, ApiError> {
    let len = bytes.len().to_string();
    let api_ver = DAEMON_API_VERSION.to_string();
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    let fail = || {
        ApiError::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            "artifact metadata is not HTTP-safe",
        )
    };
    insert_header(headers, header::CONTENT_TYPE.as_str(), media_type).map_err(|_| fail())?;
    insert_header(headers, header::CONTENT_LENGTH.as_str(), &len).map_err(|_| fail())?;
    insert_header(headers, DAEMON_API_VERSION_HEADER, &api_ver).map_err(|_| fail())?;
    for &(k, v) in extra {
        insert_header(headers, k, v).map_err(|_| fail())?;
    }
    Ok(response)
}

async fn artifact_snapshot_download_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(snapshot_id): Path<String>,
) -> Result<Response, ApiError> {
    let snapshot_id = match parse_record_ref(&format!("artifact-snapshot:{snapshot_id}")) {
        Ok(RecordRef::ArtifactSnapshot(id)) => id,
        _ => return Err(ApiError::bad_request("invalid artifact snapshot id")),
    };
    match runtime
        .execute_operator_memory(OperatorMemoryCommand::MaterializeArtifactSnapshot { snapshot_id })
        .await
        .map_err(|e| ApiError::conflict(sanitize_error(&e)))?
    {
        MemoryResponse::ArtifactSnapshotMaterialized { blob: Some(blob) } => {
            let digest = blake3::Hash::from(blob.content_digest).to_hex();
            binary_memory_response(
                blob.bytes,
                &blob.media_type,
                &[(MEMORY_CONTENT_DIGEST_HEADER, digest.as_str())],
            )
        }
        MemoryResponse::ArtifactSnapshotMaterialized { blob: None } => {
            Err(ApiError::not_found("artifact snapshot payload unavailable"))
        }
        _ => Err(ApiError::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected native memory response",
        )),
    }
}

async fn evidence_source_download_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(evidence_id): Path<String>,
) -> Result<Response, ApiError> {
    let evidence_id = match parse_record_ref(&format!("evidence:{evidence_id}")) {
        Ok(RecordRef::Evidence(id)) => id,
        _ => return Err(ApiError::bad_request("invalid evidence id")),
    };
    match runtime
        .execute_operator_memory(OperatorMemoryCommand::ResolveEvidenceSource { evidence_id })
        .await
        .map_err(|e| ApiError::conflict(sanitize_error(&e)))?
    {
        MemoryResponse::EvidenceSourceResolved { pin, bytes } => {
            if bytes.len() as u64 != pin.byte_len {
                return Err(ApiError::status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "resolved source length does not match its canonical pin",
                ));
            }
            let digest = blake3::Hash::from(pin.content_digest).to_hex();
            let rev = pin.observed_state_revision.to_string();
            binary_memory_response(
                bytes,
                "application/octet-stream",
                &[
                    (MEMORY_CONTENT_DIGEST_HEADER, digest.as_str()),
                    (MEMORY_SOURCE_SESSION_HEADER, pin.session_id.as_str()),
                    (MEMORY_SOURCE_RUN_HEADER, pin.run_id.as_str()),
                    (MEMORY_SOURCE_STATE_REVISION_HEADER, rev.as_str()),
                ],
            )
        }
        _ => Err(ApiError::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected native memory response",
        )),
    }
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> anyhow::Result<()> {
    headers.insert(
        HeaderName::from_bytes(name.as_bytes())?,
        HeaderValue::from_str(value)?,
    );
    Ok(())
}

async fn rhai_run_handler(
    Path(name): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    let runner = runtime
        .workflow_runner()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    match runner.run_rhai(&name).await {
        Ok(output) => Ok(Json(json!({ "ok": true, "output": output }))),
        Err(error) => {
            tracing::error!("/rhai/{name}/run failed: {error}");
            Err(ApiError::bad_request(sanitize_error(&error)))
        }
    }
}

async fn context_read_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<crate::runtime::context::ContextReadRequest>,
) -> Result<impl IntoResponse, ApiError> {
    runtime
        .context
        .read_context(request)
        .await
        .map(Json)
        .map_err(|e| ApiError::graph("readContext", &e))
}

async fn context_text_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<crate::daemon::protocol::ContextTextRequest>,
) -> Result<impl IntoResponse, ApiError> {
    runtime
        .context
        .read_source_text(
            &request.session,
            request.sequence,
            request.offset,
            request.limit,
        )
        .await
        .map(Json)
        .map_err(|e| ApiError::graph("readContextText", &e))
}

async fn graph_constraints_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(run_id): Path<String>,
    Json(body): Json<crate::daemon::protocol::GraphConstraintsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    graph
        .update_constraints(&run_id, body.expected_revision, body.constraints)
        .await
        .map(Json)
        .map_err(|e| ApiError::graph("updateConstraints", &e))
}

async fn graph_dynamic_run_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<DynamicGraphRunRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_identifier("threadId", &body.thread_id)?;
    validate_text("goal", &body.goal, MAX_GRAPH_GOAL_BYTES)?;
    validate_json_object("inputs", &body.inputs)?;
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    let run = graph
        .plan_and_run(body.thread_id, body.goal, body.inputs)
        .await
        .map_err(|e| ApiError::graph("dynamicPlanAndRun", &e))?;
    Ok((StatusCode::CREATED, Json(json!({ "ok": true, "run": public_json(&run) }))))
}

async fn graph_runs_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<LimitQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let limit = query.limit.unwrap_or(DEFAULT_GRAPH_LIST_LIMIT).clamp(1, MAX_GRAPH_LIST_LIMIT);
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    let runs = graph
        .store()
        .list_runs(limit)
        .map_err(|e| ApiError::internal("listRuns", &e))?;
    let runs = runs.iter().map(graph_run_summary_json).collect::<Vec<_>>();
    Ok(Json(json!({ "runs": runs, "limit": limit })))
}

fn graph_run_detail(
    runtime: &Runtime,
    run_id: &str,
    query: GraphRunDetailQuery,
) -> Result<Value, ApiError> {
    validate_identifier("runId", run_id)?;
    let event_limit = query.events_limit.unwrap_or(DEFAULT_GRAPH_EVENT_LIMIT).clamp(1, MAX_GRAPH_EVENT_LIMIT);
    let node_limit = query.node_executions_limit.unwrap_or(DEFAULT_GRAPH_RECORD_LIMIT).clamp(1, MAX_GRAPH_RECORD_LIMIT);
    let effect_limit = query.effects_limit.unwrap_or(DEFAULT_GRAPH_RECORD_LIMIT).clamp(1, MAX_GRAPH_RECORD_LIMIT);
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    let store = graph.store();
    let run = store
        .get_run(run_id)
        .map_err(|e| ApiError::internal("getRun", &e))?
        .ok_or_else(|| ApiError::not_found("unknown graph run"))?;
    let plan = store
        .get_plan(run_id, run.value.active_plan_revision)
        .map_err(|e| ApiError::internal("getActivePlan", &e))?
        .ok_or_else(|| {
            ApiError::internal("getActivePlan", &anyhow::anyhow!("active plan record is missing"))
        })?;
    let mut nodes = store
        .list_node_executions(run_id)
        .map_err(|e| ApiError::internal("listNodeExecutions", &e))?;
    let nodes_truncated = nodes.len() > node_limit;
    if nodes_truncated {
        nodes.drain(..nodes.len().saturating_sub(node_limit));
    }
    let mut events = store
        .list_events(run_id, query.after_event, event_limit.saturating_add(1))
        .map_err(|e| ApiError::internal("listEvents", &e))?;
    let has_more_events = events.len() > event_limit;
    events.truncate(event_limit);
    let next_event_cursor = events.last().map(|e| e.value.sequence);
    let mut effects = store
        .list_effects(run_id)
        .map_err(|e| ApiError::internal("listEffects", &e))?;
    let effects_truncated = effects.len() > effect_limit;
    if effects_truncated {
        effects.drain(..effects.len().saturating_sub(effect_limit));
    }
    let consistent = store
        .get_run(run_id)
        .map_err(|e| ApiError::internal("verifyRunSnapshot", &e))?
        .is_some_and(|latest| latest.revision == run.revision);

    Ok(json!({
        "run": stored_public_json(&run),
        "activePlan": stored_public_json(&plan),
        "consistent": consistent,
        "nodeExecutions": nodes.iter().map(stored_public_json).collect::<Vec<_>>(),
        "nodeExecutionsTruncated": nodes_truncated,
        "events": events.iter().map(stored_public_json).collect::<Vec<_>>(),
        "nextEventCursor": next_event_cursor,
        "hasMoreEvents": has_more_events,
        "effects": effects.iter().map(stored_public_json).collect::<Vec<_>>(),
        "effectsTruncated": effects_truncated,
    }))
}

async fn graph_run_detail_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<GraphRunDetailQuery>,
) -> Result<impl IntoResponse, ApiError> {
    graph_run_detail(&runtime, &run_id, query).map(Json)
}

async fn run_graph_op_response<F, Fut>(
    runtime: &Runtime,
    run_id: String,
    op_name: &str,
    f: F,
) -> Result<Json<Value>, ApiError>
where
    F: FnOnce(Arc<crate::runtime::graph::GraphEngine>, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<GraphRun>> + Send + 'static,
{
    validate_identifier("runId", &run_id)?;
    let run = runtime
        .run_graph_op(run_id, f)
        .await
        .map_err(|e| ApiError::graph(op_name, &e))?;
    Ok(Json(json!({ "ok": true, "run": public_json(&run) })))
}

async fn graph_cancel_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    run_graph_op_response(&runtime, run_id, "cancelRun", |e, id| async move { e.cancel(&id).await }).await
}

async fn graph_suspend_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<ManualSuspendRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let reason = body.reason;
    run_graph_op_response(&runtime, run_id, "suspendRun", move |e, id| async move {
        e.suspend(&id, reason).await
    })
    .await
}

async fn graph_resume_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> Result<impl IntoResponse, ApiError> {
    run_graph_op_response(&runtime, run_id, "resumeRun", |e, id| async move { e.resume(&id).await }).await
}

async fn graph_approval_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<ApprovalResolutionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let payload = body.payload;
    let approved = body.approved;
    run_graph_op_response(&runtime, run_id, "resolveApproval", move |e, id| async move {
        e.resolve_approval(&id, approved, payload).await
    })
    .await
}

async fn graph_effect_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<EffectResolutionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let resolution = if body.committed {
        if body.retry.is_some() {
            return Err(ApiError::bad_request("retry is only valid when committed is false"));
        }
        let Some(output) = body.output else {
            return Err(ApiError::bad_request("output is required when committed is true"));
        };
        if let Some(receipt) = body.external_receipt_id.as_deref() {
            validate_identifier("externalReceiptId", receipt)?;
        }
        EffectResolution::Committed {
            output: output.unwrap_or(Value::Null),
            external_receipt_id: body.external_receipt_id,
        }
    } else {
        if body.output.is_some() || body.external_receipt_id.is_some() {
            return Err(ApiError::bad_request(
                "output and externalReceiptId are only valid when committed is true",
            ));
        }
        EffectResolution::NotCommitted {
            retry: body.retry.unwrap_or(false),
        }
    };
    run_graph_op_response(&runtime, run_id, "resolveEffect", move |e, id| async move {
        e.resolve_effect(&id, resolution).await
    })
    .await
}

async fn graph_template_save_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(mut request): Json<SaveTemplateRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_identifier("templateId", &request.template_id)?;
    validate_identifier("originRunId", &request.origin_run_id)?;
    request.now_ts = current_timestamp();
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    let version = save_template_from_run(graph.store(), request)
        .map_err(|e| ApiError::graph("saveTemplate", &e))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "ok": true, "templateVersion": stored_public_json(&version) })),
    ))
}

async fn graph_templates_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<LimitQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let limit = query.limit.unwrap_or(DEFAULT_GRAPH_LIST_LIMIT).clamp(1, MAX_GRAPH_LIST_LIMIT);
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    let mut versions = graph
        .store()
        .list_all_template_versions(MAX_GRAPH_RECORD_LIMIT.saturating_add(1))
        .map_err(|e| ApiError::internal("listAllTemplateVersions", &e))?;
    let version_scan_truncated = versions.len() > MAX_GRAPH_RECORD_LIMIT;
    versions.truncate(MAX_GRAPH_RECORD_LIMIT);
    let mut grouped = BTreeMap::<String, (usize, Stored<WorkflowTemplateVersion>)>::new();
    for version in versions {
        let tid = version.value.template_id.clone();
        grouped
            .entry(tid)
            .and_modify(|e| {
                e.0 += 1;
                if version.value.version > e.1.value.version {
                    e.1 = version.clone();
                }
            })
            .or_insert((1, version));
    }
    let truncated = grouped.len() > limit;
    let templates = grouped
        .into_iter()
        .take(limit)
        .map(|(template_id, (version_count, latest))| {
            public_json(&json!({
                "templateId": template_id,
                "name": latest.value.name,
                "description": latest.value.description,
                "latestVersion": latest.value.version,
                "latestPublishedAtTs": latest.value.published_at_ts,
                "versionCount": version_count,
            }))
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "templates": templates,
        "truncated": truncated,
        "versionScanTruncated": version_scan_truncated,
        "limit": limit,
    })))
}

async fn graph_template_versions_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<LimitQuery>,
) -> Result<impl IntoResponse, ApiError> {
    validate_identifier("templateId", &template_id)?;
    let limit = query.limit.unwrap_or(DEFAULT_GRAPH_LIST_LIMIT).clamp(1, MAX_GRAPH_LIST_LIMIT);
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    let mut versions = graph
        .store()
        .list_template_versions(&template_id)
        .map_err(|e| ApiError::internal("listTemplateVersions", &e))?;
    versions.reverse();
    let truncated = versions.len() > limit;
    versions.truncate(limit);
    let list = versions
        .iter()
        .map(|s| {
            public_json(&json!({
                "storeRevision": s.revision,
                "templateId": s.value.template_id,
                "version": s.value.version,
                "name": s.value.name,
                "description": s.value.description,
                "intent": s.value.intent,
                "originRunIds": s.value.origin_run_ids,
                "contentHash": s.value.content_hash,
                "createdAtTs": s.value.created_at_ts,
                "publishedAtTs": s.value.published_at_ts,
            }))
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "templateId": template_id,
        "versions": list,
        "truncated": truncated,
        "limit": limit,
    })))
}

async fn graph_template_run_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<TemplateInvocationBody>,
) -> Result<impl IntoResponse, ApiError> {
    validate_identifier("templateId", &template_id)?;
    validate_identifier("threadId", &body.thread_id)?;
    validate_json_object("inputs", &body.inputs)?;
    let selector = match body.selector {
        TemplateInvocationSelector::Latest => TemplateSelector::Latest,
        TemplateInvocationSelector::Version { version } => TemplateSelector::Version(version),
    };
    let graph = runtime
        .graph_engine()
        .map_err(|e| ApiError::feature_unavailable(&e))?;
    let template = resolve_template(graph.store(), &template_id, selector)
        .map_err(|e| ApiError::graph("resolveTemplateForRun", &e))?;
    let template_version = template.value.version;
    let mut request =
        GraphRunRequest::new(body.thread_id, template.value.graph.clone(), body.inputs);
    request.template = Some(TemplateRef {
        template_id: template_id.clone(),
        version: template_version,
    });
    let run = graph
        .run(request)
        .await
        .map_err(|e| ApiError::graph("runTemplate", &e))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "ok": true,
            "template": { "templateId": template_id, "version": template_version },
            "run": public_json(&run),
        })),
    ))
}

async fn chat_handler(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    Json(body): Json<ChatRequest>,
) -> Response {
    let session_id = match body.session_id.as_deref() {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => return ApiError::bad_request("missing sessionId — call POST /chat/new first").into_response(),
    };
    let Some(session) = runtime.get_session(&session_id).await else {
        return ApiError::not_found(format!("unknown session {session_id}")).into_response();
    };
    let message_id = body
        .message_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let request_id = uuid::Uuid::new_v4().to_string();
    tracing::info!(request_id = %request_id, session_id = %session_id, "chat request received");

    let (resolved_attachments, attachment_parts) = match resolve_chat_attachments(&body.attachments) {
        Ok(resolved) => resolved,
        Err(error) => return ApiError::bad_request(error).into_response(),
    };
    let fallback_message = body.message.unwrap_or_default();
    let canonical_message = body.canonical_message.unwrap_or_else(|| fallback_message.clone());
    let model_message = body.model_message.unwrap_or_else(|| canonical_message.clone());
    if canonical_message.is_empty()
        && model_message.is_empty()
        && fallback_message.is_empty()
        && resolved_attachments.is_empty()
    {
        return ApiError::bad_request("missing message").into_response();
    }

    use crate::harness::inbox::{self, InputKind};
    let kind = body.input_kind;
    let harness = body.harness.clone();
    let display_text = canonical_message.clone();

    let image_parts: Vec<ChatContentPart> = attachment_parts
        .iter()
        .filter(|p| matches!(p, ChatContentPart::Image { .. }))
        .cloned()
        .collect();
    let mut canonical_parts = if canonical_message.is_empty() {
        Vec::new()
    } else {
        vec![ChatContentPart::text(canonical_message)]
    };
    if canonical_parts.is_empty() {
        canonical_parts = attachment_parts.clone();
    } else {
        canonical_parts.extend(image_parts);
    }
    let mut model_parts = if model_message.is_empty() {
        Vec::new()
    } else {
        vec![ChatContentPart::text(model_message)]
    };
    model_parts.extend(attachment_parts);

    let digest = match inbox::digest(kind, &canonical_parts, &model_parts, &harness) {
        Ok(value) => value,
        Err(error) => return ApiError::internal("chatDigest", &error).into_response(),
    };
    let state = runtime.store.shared_state();
    if kind != InputKind::Followup {
        match inbox::replay(&state, &session_id, &message_id, &digest) {
            Ok(Some(r)) => {
                let mut resp = (StatusCode::OK, Json(json!({ "input": r }))).into_response();
                let _ = insert_header(resp.headers_mut(), DAEMON_REQUEST_ID_HEADER, &r.request_id);
                return resp;
            }
            Ok(None) => {}
            Err(error) if error.to_string() == "idempotency_conflict" => {
                return ApiError(StatusCode::CONFLICT, json!({ "code": "idempotency_conflict" }))
                    .into_response();
            }
            Err(error) => return ApiError::internal("chatReceipt", &error).into_response(),
        }
    }
    match crate::runtime::chat_requests::lookup(&state, &session_id, &message_id, &digest) {
        Ok(Some(receipt)) => return replay_chat_receipt(&runtime, &session, receipt).await,
        Ok(None) => {}
        Err(error) => {
            return ApiError(
                StatusCode::CONFLICT,
                json!({ "code": "idempotency_conflict", "error": error.to_string() }),
            )
            .into_response();
        }
    }
    let Ok(_permit) = runtime.sse_permits.clone().try_acquire_owned() else {
        tracing::warn!(session_id = %session_id, request_id = %request_id, "SSE connection limit reached — rejecting with 503");
        return ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "too many concurrent connections — please retry later" }),
        )
        .into_response();
    };
    let mut prepared = session.prepare_turn_with_attachments(
        display_text,
        canonical_parts.clone(),
        resolved_attachments,
    );
    prepared.bind_request_id(request_id.clone());
    prepared.bind_harness(harness.clone());
    let receipt = crate::runtime::chat_requests::ChatRequestReceipt {
        schema_version: 1,
        session_id: session_id.clone(),
        message_id: message_id.clone(),
        request_id: request_id.clone(),
        run: prepared.run_context().clone(),
        content_digest: digest,
    };
    let receipt_only = headers
        .get("prefer")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|p| p.trim().eq_ignore_ascii_case("respond-async")));
    let admitted = match inbox::enqueue(
        super::HumanMessageOrigin(()),
        &state,
        kind,
        receipt.clone(),
        canonical_parts,
        model_parts,
        harness,
    ) {
        Ok(v) => v,
        Err(error) => {
            let msg = error.to_string();
            let status = match msg.as_str() {
                "idempotency_conflict" => StatusCode::CONFLICT,
                "session input queue full" => StatusCode::TOO_MANY_REQUESTS,
                _ => StatusCode::BAD_REQUEST,
            };
            return ApiError(status, json!({ "code": msg })).into_response();
        }
    };
    if !admitted.fresh && kind == InputKind::Followup {
        return replay_chat_receipt(&runtime, &session, admitted.record.admission).await;
    }
    let input = admitted.record;
    let stop = runtime.queue_stop.clone();
    let wake = session.subscribe_queue();
    if kind != InputKind::Followup {
        let mut response =
            (StatusCode::ACCEPTED, Json(json!({ "input": input.receipt }))).into_response();
        let _ = insert_header(
            response.headers_mut(),
            DAEMON_REQUEST_ID_HEADER,
            &input.receipt.request_id,
        );
        if kind == InputKind::Steer && admitted.fresh {
            runtime
                .spawn_tracked(async move {
                    let _permit = _permit;
                    if let Err(e) = session.run_queued(prepared, input, stop, wake).await {
                        tracing::warn!(error = %e, "queued steering turn stopped");
                    }
                })
                .await;
        }
        return response;
    }
    let accepted =
        receipt_only.then(|| json!({ "request": receipt, "input": input.receipt, "phase": "accepted" }));
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let run_id = prepared.run_context().run_id.clone();
    let subscriber = prepared.subscribe();
    let transport_context = runtime.context.clone();
    let preview_owner = headers
        .get("x-miumiu-harness-drafts")
        .is_some_and(|v| v == "1")
        .then(|| runtime.harness().clone());
    let req_id = request_id.clone();
    let sess_id = session_id.clone();

    runtime
        .spawn_tracked(async move {
            let _permit = _permit;
            tracing::info!(request_id = %req_id, session_id = %sess_id, "starting turn execution");
            drive_chat_sse(
                session.run_queued(prepared, input, stop, wake),
                subscriber,
                tx,
                &req_id,
                &sess_id,
                Some(transport_context),
                preview_owner,
            )
            .await;
        })
        .await;

    let boxed: ChatEventStream = Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx));
    let mut response = match accepted {
        Some(value) => (StatusCode::ACCEPTED, Json(value)).into_response(),
        None => Sse::new(boxed).into_response(),
    };
    let h = response.headers_mut();
    let _ = insert_header(h, DAEMON_REQUEST_ID_HEADER, &request_id);
    let _ = insert_header(h, "x-miumiu-run-id", &run_id);
    let _ = insert_header(h, "x-miumiu-message-id", &message_id);
    response
}

async fn replay_chat_receipt(
    runtime: &Runtime,
    session: &SessionAgent,
    receipt: crate::runtime::chat_requests::ChatRequestReceipt,
) -> Response {
    let run = match crate::runtime::run::RunEngine::new(runtime.store.clone()).get_run(&receipt.run.run_id) {
        Ok(r) => r,
        Err(e) => return ApiError::internal("chatReceipt", &e).into_response(),
    };
    let input = match crate::harness::inbox::receipt(
        &runtime.store.shared_state(),
        session.session_id(),
        &receipt.message_id,
    ) {
        Ok(v) => v,
        Err(e) => return ApiError::internal("chatInputReceipt", &e).into_response(),
    };
    let status = run.map(|r| r.status).unwrap_or_else(|| {
        if session.has_request(&receipt.request_id)
            || input
                .as_ref()
                .is_some_and(|r| r.delivery == crate::harness::inbox::Delivery::Pending)
        {
            crate::runtime::run::RunStatus::Running
        } else {
            crate::runtime::run::RunStatus::Interrupted
        }
    });
    #[cfg(feature = "feature-work")]
    let work_receipts = match runtime.work_intake() {
        Some(intake) => match intake.receipts(&receipt.session_id, &receipt.message_id).await {
            Ok(r) => r,
            Err(e) => return ApiError::internal("workReceipts", &e).into_response(),
        },
        None => vec![],
    };
    #[cfg(not(feature = "feature-work"))]
    let work_receipts = Vec::<serde_json::Value>::new();
    let req_id = receipt.request_id.clone();
    let msg_id = receipt.message_id.clone();
    let mut response = Json(json!({
        "request": receipt, "status": status, "input": input,
        "sessionRead": { "sessionId": session.session_id() },
        "workReceipts": work_receipts
    }))
    .into_response();
    let h = response.headers_mut();
    let _ = insert_header(h, DAEMON_REQUEST_ID_HEADER, &req_id);
    let _ = insert_header(h, "x-miumiu-message-id", &msg_id);
    response
}

async fn drive_chat_sse<F>(
    turn: F,
    mut subscriber: tokio::sync::broadcast::Receiver<AgentEvent>,
    tx: tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    request_id: &str,
    session_id: &str,
    context: Option<Arc<crate::runtime::context::ContextCoordinator>>,
    preview_owner: Option<Arc<crate::harness::AttemptCoordinator>>,
) where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let (finished, mut result) = tokio::sync::oneshot::channel();
    let execute = async move {
        let _ = finished.send(turn.await);
    };
    let stream = async move {
        let mut turn_completed = false;
        let mut terminal_event_seen = false;
        let mut client_connected = true;
        let mut agent_events_open = true;

        loop {
            tokio::select! {
                outcome = &mut result, if !turn_completed => {
                    let result = outcome.expect("tracked turn completed");
                    turn_completed = true;
                    if let Err(error) = result {
                        tracing::error!(request_id, session_id, "chat turn failed: {error}");
                        forward_sse(&tx, &mut client_connected, error_event(sanitize_error(&error))).await;
                        break;
                    }
                    if terminal_event_seen || !agent_events_open {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(SSE_HEARTBEAT_INTERVAL_SECS)), if client_connected => {
                    forward_sse(&tx, &mut client_connected, Event::default().data("")).await;
                }
                event = subscriber.recv(), if agent_events_open => {
                    match event {
                        Ok(AgentEvent::Done { stop_reason, .. }) => {
                            terminal_event_seen = true;
                            forward_sse(&tx, &mut client_connected, Event::default().event("done").data(stop_reason.to_string())).await;
                            tracing::info!(request_id, session_id, "turn completed successfully");
                            if turn_completed { break; }
                        }
                        Ok(AgentEvent::Error { message }) => {
                            terminal_event_seen = true;
                            forward_sse(&tx, &mut client_connected, error_event(sanitize_error_str(&message))).await;
                            if turn_completed { break; }
                        }
                        Ok(agent_event) => {
                            match &agent_event {
                                AgentEvent::TextDelta { delta } => {
                                    for part in presentation::text_chunks(delta) {
                                        forward_sse(&tx, &mut client_connected, Event::default().event("text_delta").data(part)).await;
                                    }
                                    continue;
                                }
                                AgentEvent::Reasoning { delta } => {
                                    for part in presentation::text_chunks(delta) {
                                        forward_sse(&tx, &mut client_connected, Event::default().event("reasoning").data(part)).await;
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                            if let Some(event) = presentation::tool_event(&agent_event, context.as_deref(), session_id).await {
                                forward_sse(&tx, &mut client_connected, event).await;
                                continue;
                            }
                            let sse_event = match &agent_event {
                                AgentEvent::HarnessDraft { draft } => {
                                    let Some(owner) = preview_owner.as_ref() else { continue; };
                                    let current = owner.ledger().snapshot(&draft.key.run_id).ok().flatten()
                                        .and_then(|s| owner.current_draft(&s));
                                    if !current.is_some_and(|d| d.key == draft.key && d.live_sequence == draft.live_sequence) {
                                        continue;
                                    }
                                    json_event("harness_draft", json!(draft))
                                }
                                AgentEvent::TurnStart { turn } => json_event("turn_start", json!({ "turn": turn })),
                                AgentEvent::Progress { epoch, model_iterations, compacted_messages, usage } => {
                                    json_event("progress", json!({
                                        "epoch": epoch,
                                        "modelIterations": model_iterations,
                                        "compactedMessages": compacted_messages,
                                        "usage": usage,
                                    }))
                                }
                                _ => continue,
                            };
                            forward_sse(&tx, &mut client_connected, sse_event).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            terminal_event_seen = true;
                            agent_events_open = false;
                            forward_sse(&tx, &mut client_connected, error_event(format!("dropped {n} events (slow client)"))).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            agent_events_open = false;
                            if turn_completed { break; }
                        }
                    }
                }
            }
        }
    };
    tokio::join!(execute, stream);
}

async fn forward_sse(
    tx: &tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    client_connected: &mut bool,
    event: Event,
) {
    if !*client_connected {
        return;
    }
    if !matches!(
        tokio::time::timeout(Duration::from_secs(3), tx.send(Ok(event))).await,
        Ok(Ok(()))
    ) {
        *client_connected = false;
    }
}

async fn chat_cancel_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let request_id = headers
        .get(DAEMON_REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if request_id.is_empty() {
        return Err(ApiError::bad_request("missing x-miumiu-request-id"));
    }
    let status = if let Some(session) = runtime.get_session(&session_id).await {
        session.cancel_input_request(request_id)
    } else {
        match crate::harness::inbox::withdraw(runtime.store.state(), &session_id, request_id) {
            Ok(true) => Ok("withdrawn"),
            Ok(false) => match runtime.get_session(&session_id).await {
                Some(session) => session.cancel_input_request(request_id),
                None => return Err(ApiError::not_found(format!("unknown session {session_id}"))),
            },
            Err(error) => Err(error),
        }
    }
    .map_err(|e| ApiError::internal("withdrawInput", &e))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "sessionId": session_id, "status": status })),
    ))
}

fn json_event(event_name: &str, payload: Value) -> Event {
    Event::default().event(event_name).data(payload.to_string())
}

fn error_event(message: impl Into<String>) -> Event {
    let message = message.into();
    Event::default().event("error").data(presentation::prefix(
        &message,
        crate::daemon::protocol::MAX_TRANSPORT_FIELD_BYTES,
    ))
}

fn resolve_chat_attachments(
    raw: &[crate::runtime::conversation::AttachmentRef],
) -> Result<(Vec<crate::runtime::conversation::AttachmentRef>, Vec<ChatContentPart>), String> {
    const MAX_CHAT_ATTACHMENTS: usize = 16;
    const MAX_CHAT_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
    if raw.len() > MAX_CHAT_ATTACHMENTS {
        return Err(format!("too many attachments (max {MAX_CHAT_ATTACHMENTS})"));
    }
    let mut resolved = Vec::with_capacity(raw.len());
    let mut parts = Vec::with_capacity(raw.len());
    for item in raw {
        let trimmed = item.path.trim();
        if trimmed.is_empty() {
            return Err("attachment path must not be empty".to_string());
        }
        let canonical = std::fs::canonicalize(trimmed)
            .map_err(|e| format!("attachment '{trimmed}' cannot be accessed: {e}"))?;
        let meta = std::fs::metadata(&canonical)
            .map_err(|e| format!("attachment '{}' cannot be inspected: {e}", canonical.display()))?;
        if !meta.is_file() {
            return Err(format!("attachment '{}' must be a regular file", canonical.display()));
        }
        let (detected_mime, is_image) = crate::runtime::conversation::mime_type_for_path(&canonical);
        let size_bytes = meta.len();
        if is_image && size_bytes > MAX_CHAT_IMAGE_BYTES {
            return Err(format!("image attachment '{}' exceeds 32 MiB limit", canonical.display()));
        }
        let name = if !item.name.trim().is_empty() {
            item.name.trim().to_string()
        } else {
            canonical
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment")
                .to_string()
        };
        let mime_type = detected_mime.or_else(|| item.mime_type.clone());
        let canonical_path = canonical.to_string_lossy().into_owned();
        if is_image {
            parts.push(ChatContentPart::Image {
                source: crate::llm::types::ImageSource::LocalPath {
                    path: canonical_path.clone(),
                },
                alt: Some(name.clone()),
            });
        } else {
            parts.push(ChatContentPart::text(format!("[Attached file: {name} ({canonical_path})]")));
        }
        resolved.push(crate::runtime::conversation::AttachmentRef {
            path: canonical_path,
            name,
            mime_type,
            size_bytes: Some(size_bytes),
            is_image,
        });
    }
    Ok((resolved, parts))
}

impl ChatServer {
    #[cfg(test)]
    pub(crate) fn abort_for_test(&self) {
        self.task.abort();
    }

    pub async fn start(
        runtime: Arc<Runtime>,
        port: u16,
        auth_token: Option<String>,
        memory_operator_capability: String,
        shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        Self::start_with_listener(
            runtime,
            listener,
            auth_token,
            memory_operator_capability,
            shutdown,
        )
        .await
    }

    pub async fn start_with_listener(
        runtime: Arc<Runtime>,
        listener: tokio::net::TcpListener,
        auth_token: Option<String>,
        memory_operator_capability: String,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            listener.local_addr()?.ip().is_loopback(),
            "daemon listener must use a loopback address"
        );
        anyhow::ensure!(
            (32..=128).contains(&memory_operator_capability.len())
                && memory_operator_capability
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
            "memory operator capability has an invalid format"
        );
        runtime.recover_chat_queue().await?;

        let data_root = runtime.paths().root.clone();
        let app = Router::new()
            .merge(super::work::routes())
            .merge(super::harness::routes())
            .route("/health", get(health_handler))
            .route("/reload", post(reload_handler))
            .route("/v1/bootstrap", get(bootstrap_handler))
            .route("/v1/setup/status", get(setup_status_handler))
            .route("/v1/setup", post(setup_handler))
            .route("/v1/setup/skip", post(setup_skip_handler))
            .route("/v1/settings", get(settings_get_handler).post(settings_update_handler))
            .route("/v1/events", get(event_stream_handler))
            .route("/v1/projects", get(list_projects_handler).post(create_project_handler))
            .route(
                "/v1/projects/{project_id}",
                patch(update_project_handler).delete(delete_project_handler),
            )
            .route(
                "/v1/sessions/{session_id}",
                get(session_snapshot_handler)
                    .patch(update_session_handler)
                    .delete(delete_session_handler),
            )
            .route(
                "/v1/sessions/{session_id}/runs/{run_id}/working-context",
                get(working_context_handler),
            )
            .route("/v1/sessions/{session_id}/commands", post(session_command_handler))
            .route("/v1/sessions/{session_id}/notices", post(session_notice_handler))
            .route("/v1/sessions/{session_id}/clear", post(session_clear_handler))
            .route("/v1/sessions/{session_id}/history", post(session_history_handler))
            .route("/v1/sessions/{session_id}/fork", post(fork_session_handler))
            .route("/v1/tools/execute", post(execute_tool_handler))
            .route("/v1/tools/calls/{tool_call_id}", get(tool_call_handler))
            .route("/v1/logs", get(recent_logs_handler))
            .route("/v1/catalog", get(catalog_handler))
            .route("/v1/catalog/refresh", post(catalog_refresh_handler))
            .route("/v1/catalog/diff", post(catalog_diff_handler))
            .route("/v1/catalog/reset", post(catalog_reset_handler))
            .route("/v1/plugins", get(plugins_handler))
            .route("/v1/workspace/files", get(workspace_files_handler))
            .route("/v1/models/chat-route", post(set_chat_route_handler))
            .route("/chat/new", post(chat_new_handler))
            .route("/chat/{session_id}/cancel", post(chat_cancel_handler))
            .route("/chat", post(chat_handler).layer(DefaultBodyLimit::max(MAX_CHAT_BODY_BYTES)))
            .route("/context/read", post(context_read_handler))
            .route("/context/source-text", post(context_text_handler))
            .route("/graph/runs/{run_id}/constraints", post(graph_constraints_handler))
            .route(
                "/memory/operator",
                post(memory_operator_handler)
                    .layer(DefaultBodyLimit::max(MAX_MEMORY_OPERATOR_JSON_BYTES)),
            )
            .route(
                "/memory/artifacts/snapshots",
                post(artifact_snapshot_upload_handler)
                    .layer(tower_http::limit::RequestBodyLimitLayer::new(MAX_ARTIFACT_UPLOAD_BYTES)),
            )
            .route(
                "/memory/artifacts/snapshots/{snapshot_id}/content",
                get(artifact_snapshot_download_handler),
            )
            .route("/memory/evidence/{evidence_id}/source", get(evidence_source_download_handler))
            .route("/rhai/{name}/run", post(rhai_run_handler))
            .route("/graph/runs/dynamic", post(graph_dynamic_run_handler))
            .route("/graph/runs", get(graph_runs_handler))
            .route("/graph/runs/{run_id}", get(graph_run_detail_handler))
            .route("/graph/runs/{run_id}/cancel", post(graph_cancel_handler))
            .route("/graph/runs/{run_id}/suspend", post(graph_suspend_handler))
            .route("/graph/runs/{run_id}/resume", post(graph_resume_handler))
            .route("/graph/runs/{run_id}/approval", post(graph_approval_handler))
            .route("/graph/runs/{run_id}/effect", post(graph_effect_handler))
            .route("/graph/templates", get(graph_templates_handler).post(graph_template_save_handler))
            .route("/graph/templates/{template_id}/versions", get(graph_template_versions_handler))
            .route("/graph/templates/{template_id}/runs", post(graph_template_run_handler))
            .layer(DefaultBodyLimit::max(MAX_DEFAULT_JSON_BODY_BYTES))
            .layer(middleware::from_fn_with_state(
                AuthState {
                    general_token: auth_token,
                    memory_operator_capability,
                    data_root,
                },
                auth_middleware,
            ))
            .with_state(runtime);

        let bound_port = listener.local_addr()?.port();
        tracing::info!("miumiu daemon listening on 127.0.0.1:{bound_port}");
        let task = tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move {
                    let _ = shutdown.changed().await;
                })
                .await
                .map_err(anyhow::Error::from)
        });
        Ok(Self {
            port: bound_port,
            task,
        })
    }

    pub async fn wait_for_shutdown(mut self, timeout: Duration) -> anyhow::Result<()> {
        match tokio::time::timeout(timeout, &mut self.task).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(anyhow::anyhow!(
                "daemon server task on port {} failed: {error}",
                self.port
            )),
            Err(_) => {
                self.task.abort();
                let _ = self.task.await;
                anyhow::bail!(
                    "daemon server on port {} did not shut down within {timeout:?} and was aborted",
                    self.port
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::client::{ChatResponse, ChatSubmission, DaemonClient, OwnedAgentEvents};
    use crate::daemon::protocol::{
        ControlStatus, ContextTextRequest, ContextTextResponse, DaemonBootstrap, GraphConstraintsRequest, ModelRouteRequest, ProviderSettingsPatch,
        SessionCommand, SessionCommandRequest, SessionHistoryRequest, SessionHistoryResponse,
        SessionPageQuery, SessionSnapshot, SettingsSnapshot, SetupResponse, ToolExecuteRequest,
        ToolExecuteResponse, UpdateProjectRequest, UpdateSessionRequest, UpdateSettingsRequest,
        UpdateSettingsResponse, WorkingContextView, MAX_RUNTIME_EVENT_BYTES, MAX_SESSION_PAGE_BYTES,
    };

    struct TransportTestBundle;
    impl crate::composition::Bundle for TransportTestBundle {
        fn name() -> &'static str {
            "transport-test"
        }
        fn default_profile() -> crate::features::FeatureProfile {
            let mut profile = crate::features::minimal_profile();
            profile
                .features
                .retain(|instance| instance.feature.as_str() == crate::features::WORKSPACE_READ);
            profile
        }
        fn compiled_features() -> &'static [&'static str] {
            &[crate::features::WORKSPACE_READ]
        }
        fn compiled_providers() -> &'static [ProviderId] {
            &[ProviderId::OpenRouter]
        }
    }

    async fn transport_test_runtime() -> (tempfile::TempDir, Arc<Runtime>) {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            json!({
                "workspaceRoot": temp.path(),
                "agents": crate::runtime::config::AgentProfilesConfig::from_profile(
                    <TransportTestBundle as crate::composition::Bundle>::default_profile()
                ),
                "llm": {
                    "providers": {
                        "openrouter": { "apiKey": "stub", "baseUrl": "http://127.0.0.1:1" },
                        "openai": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1",
                            "models": {
                                "transport-openai": {
                                    "name": "Transport OpenAI",
                                    "limit": { "context": 32768, "output": 1024 }
                                }
                            }
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "transport-original" },
                        "general": { "provider": "openrouter", "model": "transport-original" },
                        "memory_dream": { "provider": "openrouter", "model": "transport-original" },
                        "memory_lawyer": { "provider": "openrouter", "model": "transport-original" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let runtime = Arc::new(Runtime::start::<TransportTestBundle>(&paths).await.unwrap());
        (temp, runtime)
    }

    async fn create_session(
        client: &DaemonClient,
        project_id: Option<&str>,
        title: Option<&str>,
    ) -> String {
        let created: Value = client
            .post_json(
                "/chat/new",
                &ChatNewRequest {
                    project_id: project_id.map(str::to_string),
                    title: title.map(str::to_string),
                },
            )
            .await
            .unwrap();
        created["sessionId"].as_str().unwrap().to_string()
    }

    async fn drain_events(events: &mut OwnedAgentEvents) -> Vec<AgentEvent> {
        let mut collected = Vec::new();
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(ev) = events.recv().await {
                if let Ok(parsed) = ev {
                    collected.push(parsed);
                }
            }
        })
        .await
        .unwrap();
        collected
    }

    async fn resp_json<T: serde::de::DeserializeOwned>(resp: Response) -> T {
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn req_with_cap(
        client: &reqwest::Client,
        port: u16,
        cap: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> reqwest::Response {
        let mut req = client
            .request(method, format!("http://127.0.0.1:{port}{path}"))
            .header(MEMORY_OPERATOR_CAPABILITY_HEADER, cap)
            .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION.to_string());
        if let Some(json_body) = body {
            req = req.json(&json_body);
        }
        req.send().await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_message_identity_replays_receipt_and_conflicting_body_never_starts_another_run() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let session = create_session(&server.client, None, None).await;
        let submission = ChatSubmission::new(
            "Only this is the human original.".into(),
            "Expanded reference text is not human authority.".into(),
        );
        let request_id = match server.client.submit_chat(&session, &submission).await.unwrap() {
            ChatResponse::Stream { request_id, mut events } => {
                let _ = drain_events(&mut events).await;
                events.shutdown().await;
                request_id
            }
            _ => panic!("first request must stream"),
        };
        let first = match server.client.submit_chat(&session, &submission).await.unwrap() {
            ChatResponse::Existing(receipt) => receipt,
            _ => panic!("duplicate must be JSON receipt"),
        };
        assert_eq!(first.request.request_id, request_id);
        let wc_path = format!(
            "/v1/sessions/{}/runs/{}/working-context",
            session, first.request.run.run_id
        );
        let working: WorkingContextView = server
            .client
            .get_json::<Option<WorkingContextView>>(&wc_path, &[])
            .await
            .unwrap()
            .expect("ordinary run has a working-context original");
        assert_eq!(working.run_id, first.request.run.run_id);
        assert!(working.revision >= 1 && working.source_count > 0);
        let encoded = serde_json::to_string(&working).unwrap();
        assert!(!encoded.contains(&submission.canonical_message));
        assert!(!encoded.contains(&submission.model_message));
        let other: Option<WorkingContextView> = server
            .client
            .get_json(
                &format!("/v1/sessions/other-session/runs/{}/working-context", first.request.run.run_id),
                &[],
            )
            .await
            .unwrap();
        assert!(other.is_none());
        runtime
            .store
            .claim_internal_session(
                "reserved-work-intake",
                crate::runtime::store::InternalSessionPurpose::WorkIntake,
            )
            .unwrap();
        let reserved: Option<WorkingContextView> = server
            .client
            .get_json(
                &format!(
                    "/v1/sessions/reserved-work-intake/runs/{}/working-context",
                    first.request.run.run_id
                ),
                &[],
            )
            .await
            .unwrap();
        assert!(reserved.is_none());

        let mut conflict = submission.clone();
        conflict.canonical_message.push('!');
        assert!(server
            .client
            .submit_chat(&session, &conflict)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("409"));
        let turns = runtime.store.load_conversation_turns(&session).await.unwrap();
        assert_eq!(
            turns
                .iter()
                .filter(|t| t.run_kind == crate::runtime::run::RunKind::Chat)
                .count(),
            1
        );
        assert!(matches!(
            &turns[0].items[0].content,
            crate::runtime::conversation::ConversationItemContent::UserMessage { text, .. }
                if text == &submission.canonical_message
        ));
        let fresh = ChatSubmission::new(
            submission.canonical_message.clone(),
            submission.model_message.clone(),
        );
        match server.client.submit_chat(&session, &fresh).await.unwrap() {
            ChatResponse::Stream { request_id: second, events } => {
                assert_ne!(second, request_id);
                events.shutdown().await;
            }
            _ => panic!("new identity with identical content is a new request"),
        }
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_route_and_catalog_use_actual_runtime_adapters() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        assert!(runtime.llm_registry.provider(ProviderId::OpenAi).unwrap().is_authenticated());
        assert!(!runtime.router().has_provider(ProviderId::OpenAi));
        assert!(runtime.router().has_provider(ProviderId::OpenRouter));
        assert!(runtime.llm_registry.get_model(ProviderId::OpenAi, "transport-openai").is_some());

        let denied: anyhow::Result<Value> = server
            .client
            .post_json(
                "/v1/models/chat-route",
                &ModelRouteRequest {
                    provider: "openai".into(),
                    model: "transport-openai".into(),
                    reasoning_effort: None,
                },
            )
            .await;
        assert!(denied.is_err());
        assert_eq!(runtime.llm_registry.route_for(TaskType::Chat).unwrap().model, "transport-original");

        let bootstrap = server.client.bootstrap().await.unwrap();
        assert!(bootstrap.providers.iter().any(|p| p.id == ProviderId::OpenRouter));
        assert!(bootstrap.providers.iter().all(|p| p.id != ProviderId::OpenAi));
        assert!(bootstrap.models.iter().all(|m| m.info.provider != ProviderId::OpenAi));

        let catalog: Value = server.client.get_json("/v1/catalog", &[]).await.unwrap();
        let catalog_models = catalog["models"].as_array().unwrap();
        assert!(catalog_models.iter().all(|m| m["info"]["provider"] != "openai"));
        assert!(catalog_models.iter().any(|m| m["info"]["provider"] == "openrouter"));

        let accepted: Value = server
            .client
            .post_json(
                "/v1/models/chat-route",
                &ModelRouteRequest {
                    provider: "openrouter".into(),
                    model: "transport-supported".into(),
                    reasoning_effort: Some(crate::llm::types::ReasoningEffort::High),
                },
            )
            .await
            .unwrap();
        assert_eq!(accepted["ok"], true);
        assert_eq!(accepted["route"]["reasoningEffort"], "high");
        assert_eq!(
            server.client.bootstrap().await.unwrap().chat_route.and_then(|r| r.reasoning_effort),
            Some(crate::llm::types::ReasoningEffort::High)
        );
        assert_eq!(
            runtime.llm_registry.route_for(TaskType::Chat).unwrap().model,
            "transport-supported"
        );
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_tool_and_text_sse_keep_completion_and_exact_original_pages() {
        use crate::runtime::run::RunContext;
        use crate::tools::types::{MemoryExposureContract, ToolEffectContract};
        let (temp, runtime) = transport_test_runtime().await;
        let original = "原文\n".repeat(300_000);
        assert!(original.len() > 2 * 1024 * 1024);
        std::fs::write(temp.path().join("large.txt"), &original).unwrap();
        let original_server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let read: ToolExecuteResponse = original_server
            .client
            .post_json(
                "/v1/tools/execute",
                &ToolExecuteRequest {
                    operation_id: "large-read".into(),
                    session_id: "default".into(),
                    tool: "read".into(),
                    input: json!({ "path": "large.txt" }),
                },
            )
            .await
            .unwrap();
        assert!(read.result.success);
        assert_eq!(read.result.output["content"], original);
        assert_eq!(read.result.output["truncated"], false);
        let full_result = serde_json::to_string(&read.result).unwrap();

        let start = AgentEvent::ToolStart {
            tool_name: "read".into(),
            tool_call_id: "large-arguments".into(),
            arguments: json!({ "path": "large.txt", "note": "x".repeat(2 * 1024 * 1024) }),
            effect_contract: ToolEffectContract::read_only(),
            memory_exposure: MemoryExposureContract::none(),
        };
        let run = RunContext::external("default", "transport-sse", runtime.feature_snapshot());
        runtime
            .context
            .append(
                &run,
                "large-arguments:call".into(),
                mmdb::context::HistoryKind::ToolCall {
                    call_id: "large-arguments".into(),
                    tool_name: "read".into(),
                    message_id: None,
                },
                serde_json::to_value(&start).unwrap(),
            )
            .await
            .unwrap();

        let large_delta = "界\n\n".repeat(300_000);
        let expected_text = format!("A\nB{large_delta}");
        let scripted = Arc::new(vec![
            start,
            AgentEvent::ToolEnd {
                tool_name: "read".into(),
                tool_call_id: "large-read".into(),
                result: full_result,
                success: read.result.success,
                outcome: read.result.outcome,
                error: read.result.error.clone(),
            },
            AgentEvent::TextDelta { delta: "A".into() },
            AgentEvent::TextDelta { delta: "\n".into() },
            AgentEvent::TextDelta { delta: "B".into() },
            AgentEvent::TextDelta { delta: large_delta },
            AgentEvent::Reasoning { delta: String::new() },
            AgentEvent::Done {
                stop_reason: crate::llm::types::StopReason::Stop,
                usage: Default::default(),
            },
        ]);
        let context = runtime.context.clone();
        let router = Router::new().route(
            "/chat",
            post(move || {
                let events = scripted.clone();
                let context = context.clone();
                async move {
                    let (sender, receiver) = tokio::sync::broadcast::channel(16);
                    let (tx, rx) = tokio::sync::mpsc::channel(4);
                    let turn = async move {
                        for event in events.iter() {
                            sender.send(event.clone()).unwrap();
                        }
                        Ok(())
                    };
                    tokio::spawn(drive_chat_sse(
                        turn,
                        receiver,
                        tx,
                        "bounded-test",
                        "default",
                        Some(context),
                        None,
                    ));
                    let mut response =
                        Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx)).into_response();
                    response.headers_mut().insert(
                        DAEMON_REQUEST_ID_HEADER,
                        HeaderValue::from_static("bounded-test"),
                    );
                    response
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = DaemonClient::connected_for_test(port, "test-cap-000000000000000000000000".into());
        let events = match client.submit_chat("default", &ChatSubmission::new("hi".into(), "hi".into())).await.unwrap() {
            ChatResponse::Stream { mut events, .. } => drain_events(&mut events).await,
            _ => panic!("expected sse stream"),
        };
        handle.abort();

        let mut reassembled = String::new();
        let mut saw_done = false;
        let mut saw_tool_end = false;
        for ev in &events {
            match ev {
                AgentEvent::TextDelta { delta } => reassembled.push_str(delta),
                AgentEvent::Done { .. } => saw_done = true,
                AgentEvent::ToolEnd { tool_call_id, success, .. } if tool_call_id == "large-read" => {
                    saw_tool_end = *success;
                }
                _ => {}
            }
        }
        assert!(saw_done && saw_tool_end);
        assert_eq!(reassembled, expected_text);

        let page: ContextTextResponse = original_server
            .client
            .post_json(
                "/context/source-text",
                &ContextTextRequest {
                    session: "default".into(),
                    sequence: 1,
                    offset: 0,
                    limit: 65_536,
                },
            )
            .await
            .unwrap();
        assert!(!page.text.is_empty());
        drop(original_server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_history_pages_preserve_all_turns_items_and_stale_cursor_detection() {
        use crate::runtime::conversation::{
            ConversationItemContent, ConversationItemRecord, ConversationStatus,
            ConversationTurnRecord,
        };
        use crate::runtime::run::RunKind;
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let mut expected = Vec::new();
        for index in 0..70 {
            let mut turn = ConversationTurnRecord::new(
                "default",
                format!("page-turn-{index}"),
                RunKind::Workflow,
                format!("turn-{index}:{}", "z".repeat(256 * 1024)),
            );
            turn.status = ConversationStatus::Completed;
            runtime.store.upsert_conversation_turn(&turn).await.unwrap();
            expected.push(turn);
        }
        let mut wide = ConversationTurnRecord::new("default", "many-items", RunKind::Workflow, "wide");
        wide.status = ConversationStatus::Completed;
        for index in 1..140 {
            wide.items.push(ConversationItemRecord {
                source: None,
                item_id: format!("wide:{index}"),
                sequence: index,
                revision: 1,
                status: ConversationStatus::Completed,
                started_at_ts: wide.started_at_ts,
                completed_at_ts: Some(wide.started_at_ts),
                content: ConversationItemContent::Notice {
                    level: crate::runtime::conversation::NoticeLevel::Info,
                    text: format!("row {index}"),
                },
            });
        }
        runtime.store.upsert_conversation_turn(&wide).await.unwrap();
        expected.push(wide);
        assert!(serde_json::to_vec(&expected).unwrap().len() > 16 * 1024 * 1024);

        let first: SessionSnapshot = server.client.get_json("/v1/sessions/default", &[]).await.unwrap();
        assert!(serde_json::to_vec(&first).unwrap().len() <= MAX_SESSION_PAGE_BYTES);
        assert!(first.next_cursor.is_some());

        let mut cursor = first.next_cursor.clone();
        let mut all_ids: Vec<String> = first.conversations.iter().map(|t| t.run_id.clone()).collect();
        let mut pages = 1;
        while let Some(next) = cursor {
            let page: SessionSnapshot = server
                .client
                .get_json("/v1/sessions/default", &[("cursor", next)])
                .await
                .unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_SESSION_PAGE_BYTES);
            all_ids.extend(page.conversations.iter().map(|t| t.run_id.clone()));
            cursor = page.next_cursor;
            pages += 1;
        }
        assert!(pages > 1);
        let merged = server.client.session("default").await.unwrap();
        assert_eq!(merged.conversations.len(), expected.len());
        let mut unique_ids = Vec::new();
        for id in all_ids {
            if unique_ids.last() != Some(&id) {
                unique_ids.push(id);
            }
        }
        assert_eq!(unique_ids.len(), expected.len());

        // Appending a new turn makes the previous cursor return 409 CONFLICT.
        let mut extra = ConversationTurnRecord::new("default", "late-turn", RunKind::Workflow, "new");
        extra.status = ConversationStatus::Completed;
        runtime.store.upsert_conversation_turn(&extra).await.unwrap();
        let stale = session_snapshot_handler(
            State(runtime.clone()),
            Path("default".into()),
            Query(SessionPageQuery { cursor: first.next_cursor }),
        )
        .await;
        assert!(matches!(stale, Err(ApiError(StatusCode::CONFLICT, _))));
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn runtime_sse_bounds_cumulative_items_and_requests_paged_resync() {
        use crate::runtime::conversation::{
            ConversationEvent, ConversationItemContent, ConversationStatus, ConversationTurnRecord,
        };
        use crate::runtime::run::RunKind;
        let big = "界".repeat(800_000);
        let mut turn = ConversationTurnRecord::new("default", "big-run", RunKind::Chat, "input");
        let mut item = turn.items[0].clone();
        item.item_id = "big-run:assistant".into();
        item.sequence = 1;
        item.revision = 23;
        item.status = ConversationStatus::Completed;
        item.content = ConversationItemContent::AssistantMessage { text: big.clone() };
        turn.items.push(item.clone());

        let mut wide_turn = ConversationTurnRecord::new("default", "wide-run", RunKind::Chat, "wide");
        for idx in 1..400 {
            wide_turn.items.push(crate::runtime::conversation::ConversationItemRecord {
                source: None,
                item_id: format!("wide-run:{idx}"),
                sequence: idx,
                revision: 1,
                status: ConversationStatus::Completed,
                started_at_ts: wide_turn.started_at_ts,
                completed_at_ts: Some(wide_turn.started_at_ts),
                content: ConversationItemContent::Notice {
                    level: crate::runtime::conversation::NoticeLevel::Info,
                    text: "entry ".repeat(200),
                },
            });
        }

        let ev_item = presentation::runtime_event(
            1,
            DaemonEventPayload::Conversation(ConversationEvent::ItemCompleted {
                session_id: "default".into(),
                run_id: turn.run_id.clone(),
                item: item.clone(),
            }),
        );
        assert!(serde_json::to_vec(&ev_item).unwrap().len() <= MAX_RUNTIME_EVENT_BYTES);
        assert!(matches!(
            ev_item.payload,
            DaemonEventPayload::Conversation(ConversationEvent::ItemCompleted { .. })
        ));

        for payload in [
            DaemonEventPayload::Conversation(ConversationEvent::ItemDelta {
                session_id: "default".into(),
                run_id: turn.run_id.clone(),
                item_id: item.item_id.clone(),
                revision: 24,
                delta: big,
            }),
            DaemonEventPayload::Conversation(ConversationEvent::TurnStarted {
                session_id: "default".into(),
                run_id: wide_turn.run_id.clone(),
                turn: wide_turn,
            }),
        ] {
            let ev = presentation::runtime_event(2, payload);
            assert!(serde_json::to_vec(&ev).unwrap().len() <= MAX_RUNTIME_EVENT_BYTES);
            assert!(matches!(ev.payload, DaemonEventPayload::ResyncRequired));
        }
    }

    #[tokio::test]
    async fn dropped_sse_receiver_does_not_cancel_and_full_queue_backpressures() {
        // 1. Dropped SSE receiver must still let the turn finish cleanly.
        let (events, subscriber) = tokio::sync::broadcast::channel(8);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed_clone = completed.clone();
        let events_clone = events.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(drive_chat_sse(
            async move {
                let _ = started_tx.send(());
                let _ = finish_rx.await;
                let _ = events_clone.send(AgentEvent::TextDelta { delta: "after drop".into() });
                let _ = events_clone.send(AgentEvent::Done {
                    stop_reason: crate::llm::types::StopReason::Stop,
                    usage: Default::default(),
                });
                completed_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
            subscriber,
            tx,
            "req-drop",
            "default",
            None,
            None,
        ));
        started_rx.await.unwrap();
        let _ = finish_tx.send(());
        driver.await.unwrap();
        assert!(completed.load(std::sync::atomic::Ordering::SeqCst));

        // 2. Bounded queue applies backpressure without dropping events.
        let (events2, subscriber2) = tokio::sync::broadcast::channel(8);
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(1);
        let driver2 = tokio::spawn(drive_chat_sse(
            async move {
                for ch in ["a", "b", "c"] {
                    let _ = events2.send(AgentEvent::TextDelta { delta: ch.into() });
                }
                let _ = events2.send(AgentEvent::Done {
                    stop_reason: crate::llm::types::StopReason::Stop,
                    usage: Default::default(),
                });
                Ok(())
            },
            subscriber2,
            tx2,
            "req-bp",
            "default",
            None,
            None,
        ));
        let mut received = Vec::new();
        while let Some(item) = rx2.recv().await {
            assert!(item.is_ok());
            received.push(item.unwrap());
        }
        driver2.await.unwrap();
        assert_eq!(received.len(), 4);
    }

    #[tokio::test]
    async fn chat_cancel_handler_accepts_an_existing_session() {
        let (_temp, runtime) = transport_test_runtime().await;
        let mut headers = HeaderMap::new();
        headers.insert(DAEMON_REQUEST_ID_HEADER, HeaderValue::from_static("req-1"));
        let resp = chat_cancel_handler(
            State(runtime.clone()),
            Path("default".into()),
            headers.clone(),
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        let missing = chat_cancel_handler(
            State(runtime),
            Path("does-not-exist".into()),
            headers,
        )
        .await;
        assert!(matches!(missing, Err(ApiError(StatusCode::NOT_FOUND, _))));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bootstrap_and_session_snapshots_expose_daemon_owned_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            json!({
                "llm": {
                    "providers": { "openrouter": { "apiKey": "stub", "baseUrl": "http://127.0.0.1:1" } },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "openai/gpt-5-chat" },
                        "memory_dream": { "provider": "openrouter", "model": "openai/gpt-5-chat" },
                        "memory_lawyer": { "provider": "openrouter", "model": "openai/gpt-5-chat" },
                        "general": { "provider": "openrouter", "model": "openai/gpt-5-chat" }
                    }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::default()
            })
            .to_string(),
        )
        .unwrap();
        let runtime = Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap());

        let boot_resp = bootstrap_handler(State(runtime.clone())).await.unwrap();
        assert_eq!(boot_resp.status(), StatusCode::OK);
        assert_eq!(
            boot_resp.headers()[DAEMON_API_VERSION_HEADER].to_str().unwrap(),
            DAEMON_API_VERSION.to_string()
        );
        let bootstrap: DaemonBootstrap = resp_json(boot_resp).await;
        assert_eq!(bootstrap.data_root, paths.root);
        assert_eq!(bootstrap.default_session_id, "default");
        assert!(!bootstrap.tools.is_empty());

        let snap_resp = session_snapshot_handler(
            State(runtime.clone()),
            Path("remote-ui".into()),
            Query(SessionPageQuery::default()),
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(snap_resp.status(), StatusCode::OK);
        let snapshot: SessionSnapshot = resp_json(snap_resp).await;
        assert_eq!(snapshot.session_id, "remote-ui");
        assert!(!snapshot.tools.is_empty());

        let remote = runtime.get_session("remote-ui").await.unwrap();
        let _guard = remote.try_lock_history().unwrap();
        let conflict = session_clear_handler(State(runtime.clone()), Path("remote-ui".into())).await;
        assert!(matches!(conflict, Err(ApiError(StatusCode::CONFLICT, _))));
        drop(_guard);

        let tool_req = ToolExecuteRequest {
            operation_id: "direct-read-1".into(),
            session_id: "default".into(),
            tool: "read".into(),
            input: json!({ "path": "Cargo.toml" }),
        };
        assert!(execute_tool_handler(State(runtime.clone()), Json(tool_req.clone())).await.is_ok());
        assert_eq!(runtime.store.list_recent_tool_calls(1).await.unwrap().len(), 1);
        // Replay with identical operation_id must not create a second call.
        assert!(execute_tool_handler(State(runtime.clone()), Json(tool_req)).await.is_ok());
        assert_eq!(runtime.store.list_recent_tool_calls(2).await.unwrap().len(), 1);

        let conc = ToolExecuteRequest {
            operation_id: "direct-read-2".into(),
            session_id: "default".into(),
            tool: "read".into(),
            input: json!({ "path": "Cargo.toml" }),
        };
        let (r1, r2) = tokio::join!(
            execute_tool_handler(State(runtime.clone()), Json(conc.clone())),
            execute_tool_handler(State(runtime.clone()), Json(conc)),
        );
        assert!(matches!(r1, Ok(_) | Err(ApiError(StatusCode::CONFLICT, _))));
        assert!(matches!(r2, Ok(_) | Err(ApiError(StatusCode::CONFLICT, _))));
        assert_eq!(runtime.store.list_recent_tool_calls(3).await.unwrap().len(), 2);

        let (orig_call, orig_res) = runtime
            .context
            .call(runtime.context.access(None, mmdb::native_memory::Actor::System), |s| {
                s.tool_history("default", "direct-read-1")
            })
            .await
            .unwrap();
        let call_ev: AgentEvent =
            serde_json::from_value(runtime.context.read_json(&orig_call.unwrap()).await.unwrap())
                .unwrap();
        assert!(matches!(call_ev, AgentEvent::ToolStart { tool_call_id, .. } if tool_call_id == "direct-read-1"));
        let res_ev: AgentEvent =
            serde_json::from_value(runtime.context.read_json(&orig_res.unwrap()).await.unwrap())
                .unwrap();
        assert!(matches!(res_ev, AgentEvent::ToolEnd { success: true, .. }));

        if runtime.feature_snapshot().contains_feature_id(crate::features::PROCESS_SHELL) {
            let effect_file = temp.path().join("command-effects.txt");
            let command = format!("printf x >> '{}'", effect_file.display());
            let direct = ToolExecuteRequest {
                operation_id: "direct-effect-once".into(),
                session_id: "default".into(),
                tool: "shell".into(),
                input: json!({ "command": command }),
            };
            let session_cmd = SessionCommandRequest {
                operation_id: "session-effect-once".into(),
                command: SessionCommand::Shell { input: format!("!{command}") },
            };
            assert!(execute_tool_handler(State(runtime.clone()), Json(direct.clone())).await.is_ok());
            assert!(
                session_command_handler(State(runtime.clone()), Path("default".into()), Json(session_cmd.clone()))
                    .await
                    .is_ok()
            );
            assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "xx");
            assert!(session_clear_handler(State(runtime.clone()), Path("default".into())).await.is_ok());
            assert!(matches!(
                execute_tool_handler(State(runtime.clone()), Json(direct)).await,
                Err(ApiError(StatusCode::CONFLICT, _))
            ));
            assert!(matches!(
                session_command_handler(State(runtime.clone()), Path("default".into()), Json(session_cmd)).await,
                Err(ApiError(StatusCode::CONFLICT, _))
            ));
            assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "xx");
        } else {
            let disabled = execute_tool_handler(
                State(runtime.clone()),
                Json(ToolExecuteRequest {
                    operation_id: "disabled-shell".into(),
                    session_id: "default".into(),
                    tool: "shell".into(),
                    input: json!({ "command": "exit 0" }),
                }),
            )
            .await
            .unwrap()
            .into_response();
            let res: ToolExecuteResponse = resp_json(disabled).await;
            assert!(!res.result.success);
            assert_eq!(res.result.outcome, crate::tools::types::ToolOutcome::RejectedBeforeDispatch);
            assert!(runtime.store.get_tool_call("disabled-shell").await.unwrap().is_none());
        }
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn privileged_memory_http_requires_capability_before_limits_and_ignores_forwarded_ip() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            json!({
                "llm": {
                    "providers": { "openrouter": { "apiKey": "stub", "baseUrl": "http://127.0.0.1:1" } },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "openai/gpt-5-chat" },
                        "memory_dream": { "provider": "openrouter", "model": "openai/gpt-5-chat" },
                        "memory_lawyer": { "provider": "openrouter", "model": "openai/gpt-5-chat" },
                        "general": { "provider": "openrouter", "model": "openai/gpt-5-chat" }
                    }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::default()
            })
            .to_string(),
        )
        .unwrap();
        let runtime = Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap());
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let capability = "a".repeat(64);
        let server = ChatServer::start(runtime.clone(), 0, None, capability.clone(), shutdown_rx)
            .await
            .unwrap();
        let client = reqwest::Client::new();
        let bootstrap_url = format!("http://127.0.0.1:{}/v1/bootstrap", server.port);
        assert_eq!(client.get(&bootstrap_url).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            client
                .get(&bootstrap_url)
                .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UPGRADE_REQUIRED
        );
        assert_eq!(
            req_with_cap(&client, server.port, &capability, reqwest::Method::GET, "/v1/bootstrap", None)
                .await
                .status(),
            StatusCode::OK
        );

        for route in ["/context/read", "/graph/runs/unknown/constraints"] {
            let denied = client
                .post(format!("http://127.0.0.1:{}{route}", server.port))
                .json(&json!({}))
                .send()
                .await
                .unwrap();
            assert_eq!(denied.status(), StatusCode::UNAUTHORIZED, "{route}");
        }

        // Source-page verification via /context/read
        let context_run =
            crate::runtime::run::RunContext::chat("http-history", runtime.default_session().feature_snapshot());
        let payload = json!({ "text": "完整原文".repeat(6000) });
        let original = runtime
            .context
            .append(&context_run, "http-original".into(), mmdb::context::HistoryKind::Notice, payload.clone())
            .await
            .unwrap();
        let expected = serde_json::to_vec(&payload).unwrap();
        let test_client = DaemonClient::connected_for_test(server.port, capability.clone());
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let page: Value = test_client
                .post_json(
                    "/context/read",
                    &crate::runtime::context::ContextReadRequest::Source {
                        session: "http-history".into(),
                        sequence: original.history_sequence.unwrap(),
                        offset,
                        limit: 8192,
                    },
                )
                .await
                .unwrap();
            let page: crate::runtime::context::ContextSourcePage = serde_json::from_value(page).unwrap();
            assert_eq!(page.pin, original.pin);
            bytes.extend(page.page.bytes);
            match page.page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(bytes, expected);

        if let Ok(graph) = runtime.graph_engine() {
            let def: crate::runtime::graph::model::GraphDefinition = serde_json::from_value(json!({
                "graphId": "http-constraint-plan", "entryNodeId": "ready", "terminalNodeIds": ["ready"],
                "nodes": [{ "nodeId": "ready", "kind": "guard", "predicate": { "op": "truthy", "value": { "source": "literal", "value": true } } }]
            })).unwrap();
            let run = graph
                .create_run(crate::runtime::graph::GraphRunRequest::new("http-constraints", def, json!({})))
                .await
                .unwrap();
            let updated: GraphRun = test_client
                .post_json(
                    &format!("/graph/runs/{}/constraints", run.run_id),
                    &GraphConstraintsRequest { expected_revision: 0, constraints: vec!["read only".into()] },
                )
                .await
                .unwrap();
            assert_eq!(updated.context.constraint_revision, 1);
            assert!(test_client
                .post_json::<GraphRun, _>(
                    &format!("/graph/runs/{}/constraints", run.run_id),
                    &GraphConstraintsRequest { expected_revision: 0, constraints: vec!["stale".into()] },
                )
                .await
                .is_err());
        }

        // Auth runs BEFORE body buffering for declared-oversized requests.
        let mut unauth = tokio::net::TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
        unauth
            .write_all(
                format!(
                    "POST /memory/operator HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    MAX_MEMORY_OPERATOR_JSON_BYTES + 1
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut buf = [0_u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), unauth.read(&mut buf))
            .await
            .expect("auth waited for body")
            .unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 401"));

        let list_cmd = OperatorMemoryCommand::ListProposals {
            queue: crate::memory::system::ProposalQueue::All,
            limit: 1,
        };
        let wrong = client
            .post(format!("http://127.0.0.1:{}/memory/operator", server.port))
            .header(MEMORY_OPERATOR_CAPABILITY_HEADER, "wrong-capability")
            .json(&list_cmd)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        // Forwarded headers do not bypass capability.
        let spoofed = client
            .post(format!("http://127.0.0.1:{}/memory/operator", server.port))
            .header("x-forwarded-for", "127.0.0.1")
            .json(&list_cmd)
            .send()
            .await
            .unwrap();
        assert_eq!(spoofed.status(), StatusCode::UNAUTHORIZED);

        let accepted = req_with_cap(
            &client,
            server.port,
            &capability,
            reqwest::Method::POST,
            "/memory/operator",
            Some(serde_json::to_value(&list_cmd).unwrap()),
        )
        .await;
        if runtime.feature_snapshot().contains_feature_id(crate::features::KNOWLEDGE_MEMORY) {
            assert_eq!(accepted.status(), StatusCode::OK);
            let created = test_client
                .execute_memory(&OperatorMemoryCommand::CreateArtifactCollection {
                    operation_id: mmdb::native_memory::OperationId::new(),
                    label: "stream test".into(),
                })
                .await
                .unwrap();
            let MemoryResponse::ArtifactCollectionCreated { receipt: collection } = created else {
                panic!("expected artifact collection")
            };
            let input = temp.path().join("snapshot.input");
            let exact = b"streamed exact artifact bytes";
            std::fs::write(&input, exact).unwrap();
            let imported = test_client
                .post_artifact_snapshot(
                    mmdb::native_memory::OperationId::new(),
                    collection.id,
                    collection.availability_revision,
                    1_700_000_000_000,
                    "text/plain",
                    &input,
                )
                .await
                .unwrap();
            let MemoryResponse::ArtifactSnapshotImported { receipt: snap } = imported else {
                panic!("expected artifact snapshot import")
            };
            let out_snap = temp.path().join("snap.out");
            let snap_dl = test_client.download_artifact_snapshot(snap.id, &out_snap).await.unwrap();
            assert_eq!(snap_dl.byte_len, exact.len() as u64);
            assert_eq!(std::fs::read(&out_snap).unwrap(), exact);
            assert_eq!(std::fs::metadata(&out_snap).unwrap().permissions().mode() & 0o777, 0o600);

            let out_ev = temp.path().join("ev.out");
            let err = test_client.download_evidence_source(snap.evidence.id, &out_ev).await.err().unwrap().to_string();
            assert!(err.contains("409") && err.contains("no canonical runtime source"));
        } else {
            assert_eq!(accepted.status(), StatusCode::CONFLICT);
        }
        server.abort_for_test();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn server_shutdown_timeout_aborts_retained_task() {
        struct AbortMarker(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for AbortMarker {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let marker = AbortMarker(aborted.clone());
        let server = ChatServer {
            port: 0,
            task: tokio::spawn(async move {
                let _marker = marker;
                std::future::pending::<()>().await;
                Ok(())
            }),
        };
        let error = server.wait_for_shutdown(Duration::from_millis(1)).await.unwrap_err();
        assert!(error.to_string().contains("was aborted"));
        assert!(aborted.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn graph_redaction_validation_and_error_mapping() {
        let mut dirty = json!({
            "apiKey": "sk-secret",
            "nested": { "authorization": "Bearer tok", "keep": 1 }
        });
        redact_public_json(&mut dirty, sanitize_error_str, redact_secret_tokens);
        assert_eq!(dirty["apiKey"], "[REDACTED]");
        assert_eq!(dirty["nested"]["authorization"], "[REDACTED]");
        assert_eq!(dirty["nested"]["keep"], 1);
        let redacted = sanitize_error_str("Bearer top-secret-token /private/path");
        assert!(
            redacted.contains("<redacted>")
                && redacted.contains("<path>")
                && !redacted.contains("top-secret-token")
                && !redacted.contains("/private/path")
        );

        assert_eq!(graph_error_status("unknown run_id"), StatusCode::NOT_FOUND);
        assert_eq!(graph_error_status("revision conflict"), StatusCode::CONFLICT);
        assert_eq!(graph_error_status("planner returned invalid json"), StatusCode::BAD_GATEWAY);
        assert_eq!(graph_error_status("graph engine not configured"), StatusCode::SERVICE_UNAVAILABLE);

        // Effect resolution payload distinguishes omitted vs explicit null output.
        let omitted: EffectResolutionRequest = serde_json::from_value(json!({ "committed": true })).unwrap();
        assert!(omitted.output.is_none());
        let explicit_null: EffectResolutionRequest =
            serde_json::from_value(json!({ "committed": true, "output": null })).unwrap();
        assert_eq!(explicit_null.output, Some(None));

        // Template invocation selector requires explicit selector.
        assert!(serde_json::from_value::<TemplateInvocationBody>(json!({ "threadId": "t1" })).is_err());
        let latest: TemplateInvocationBody =
            serde_json::from_value(json!({ "threadId": "t1", "selector": "latest" })).unwrap();
        assert_eq!(latest.selector, TemplateInvocationSelector::Latest);

        // Template schema validation must not echo secret instance values.
        let err = crate::runtime::graph::templates::validate_schema_instance(
            "inputs",
            &json!({ "type": "object", "properties": { "token": { "type": "integer" } } }),
            &json!({ "token": "secret-leak-value" }),
        )
        .unwrap_err()
        .to_string();
        assert!(!err.contains("secret-leak-value"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_routes_session_metadata_and_workspace_scoping() {
        let (_temp, runtime) = transport_test_runtime().await;
        let (_tx, rx) = watch::channel(false);
        let cap = "p".repeat(64);
        let server = ChatServer::start(runtime.clone(), 0, None, cap.clone(), rx).await.unwrap();
        let http = reqwest::Client::new();

        let p_resp = req_with_cap(
            &http,
            server.port,
            &cap,
            reqwest::Method::POST,
            "/v1/projects",
            Some(json!({ "name": "Alpha", "instructions": "Be careful." })),
        )
        .await;
        assert_eq!(p_resp.status(), StatusCode::CREATED);
        let project: crate::runtime::store::ProjectRecord = p_resp.json().await.unwrap();
        assert_eq!(project.name, "Alpha");

        let client = DaemonClient::connected_for_test(server.port, cap.clone());
        let sid = create_session(&client, Some(&project.id), Some("Session A")).await;
        let renamed = req_with_cap(
            &http,
            server.port,
            &cap,
            reqwest::Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(
                serde_json::to_value(UpdateSessionRequest {
                    title: Some(Some("Renamed".into())),
                    project_id: None,
                })
                .unwrap(),
            ),
        )
        .await;
        assert_eq!(renamed.status(), StatusCode::OK);
        let updated: crate::runtime::store::ChatSessionSummary = renamed.json().await.unwrap();
        assert_eq!(updated.title, "Renamed");

        let del_proj = req_with_cap(
            &http,
            server.port,
            &cap,
            reqwest::Method::DELETE,
            &format!("/v1/projects/{}", project.id),
            None,
        )
        .await;
        assert_eq!(del_proj.status(), StatusCode::OK);
        let _ = req_with_cap(
            &http,
            server.port,
            &cap,
            reqwest::Method::PATCH,
            "/v1/projects/missing",
            Some(
                serde_json::to_value(UpdateProjectRequest {
                    name: Some("X".into()),
                    workspace_root: None,
                    instructions: None,
                })
                .unwrap(),
            ),
        )
        .await;
        server.abort_for_test();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn truncate_from_and_fork_preserve_durable_mmdb_state_across_reload() {
        let (_temp, runtime) = transport_test_runtime().await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let cap = "f".repeat(64);
        let server = ChatServer::start(runtime.clone(), 0, None, cap.clone(), shutdown_rx)
            .await
            .unwrap();
        let client = DaemonClient::connected_for_test(server.port, cap);
        let paths = runtime.paths().clone();
        let src_id = create_session(&client, None, Some("Fork Source")).await;

        let mut run_ids = Vec::new();
        for (idx, (prompt, reply)) in [("Day 1", "Louvre."), ("Day 2", "Cafes.")].iter().enumerate() {
            let run = crate::runtime::run::RunContext::chat(&src_id, runtime.feature_snapshot());
            let run_id = run.run_id.clone();
            let mut turn = crate::runtime::conversation::ConversationTurnRecord::new(
                &src_id,
                &run_id,
                crate::runtime::run::RunKind::Chat,
                *prompt,
            );
            let turn_ctx = runtime
                .context
                .clone()
                .begin_turn(run.clone(), vec![ChatContentPart::text(*prompt)], turn.clone(), None)
                .await
                .unwrap();
            let msg_id = format!("{run_id}:step:0");
            runtime
                .context
                .append(
                    &run,
                    format!("{msg_id}:start"),
                    mmdb::context::HistoryKind::AssistantStarted { message_id: msg_id.clone() },
                    json!({ "turn": 0 }),
                )
                .await
                .unwrap();
            runtime
                .context
                .append(
                    &run,
                    format!("{msg_id}:terminal"),
                    mmdb::context::HistoryKind::AssistantTerminal {
                        message_id: msg_id,
                        status: mmdb::context::MessageStatus::Completed,
                    },
                    json!({
                        "message": rig_core::completion::Message::assistant(*reply),
                        "tool_receipt_ids": Vec::<String>::new()
                    }),
                )
                .await
                .unwrap();
            turn.status = crate::runtime::conversation::ConversationStatus::Completed;
            turn.completed_at_ts = Some(100 + idx as u64);
            turn.items.push(crate::runtime::conversation::ConversationItemRecord {
                source: None,
                item_id: format!("{run_id}:assistant"),
                sequence: 1,
                revision: 1,
                status: crate::runtime::conversation::ConversationStatus::Completed,
                started_at_ts: 99,
                completed_at_ts: Some(100 + idx as u64),
                content: crate::runtime::conversation::ConversationItemContent::AssistantMessage {
                    text: (*reply).to_string(),
                },
            });
            runtime.context.present_receipt(&turn, Vec::new()).await.unwrap();
            runtime.store.upsert_conversation_turn(&turn).await.unwrap();
            drop(turn_ctx);
            run_ids.push(run_id);
        }
        let forked: crate::runtime::store::ChatSessionSummary = client
            .post_json(
                &format!("/v1/sessions/{src_id}/fork"),
                &ForkSessionRequest { up_to_run_id: Some(run_ids[0].clone()), title: Some("Branch".into()) },
            )
            .await
            .unwrap();
        let fork_id = forked.session_id;
        assert_eq!(client.session(&fork_id).await.unwrap().conversations.len(), 1);

        let truncated: SessionHistoryResponse = client
            .post_json(
                &format!("/v1/sessions/{src_id}/history"),
                &SessionHistoryRequest::TruncateFrom { run_id: run_ids[1].clone() },
            )
            .await
            .unwrap();
        assert!(truncated.removed_messages >= 1);
        let src_snap = client.session(&src_id).await.unwrap();
        let visible_before: Vec<_> = src_snap
            .conversations
            .iter()
            .filter(|t| t.disposition == crate::runtime::conversation::ConversationDisposition::Visible)
            .collect();
        assert_eq!(visible_before.len(), 1);
        assert_eq!(visible_before[0].run_id, run_ids[0]);
        shutdown_tx.send(true).unwrap();
        server.wait_for_shutdown(Duration::from_secs(5)).await.unwrap();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
        drop(runtime);

        let reloaded = Arc::new(Runtime::start::<TransportTestBundle>(&paths).await.unwrap());
        let server2 = crate::daemon::testing::TestServer::start(reloaded.clone()).await;
        let reloaded_src = server2.client.session(&src_id).await.unwrap();
        let visible_after: Vec<_> = reloaded_src
            .conversations
            .iter()
            .filter(|t| t.disposition == crate::runtime::conversation::ConversationDisposition::Visible)
            .collect();
        assert_eq!(visible_after.len(), 1);
        assert_eq!(visible_after[0].run_id, run_ids[0]);
        assert_eq!(server2.client.session(&fork_id).await.unwrap().conversations.len(), 1);
        drop(server2);
        reloaded.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_attachments_validate_and_persist_user_message_metadata() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let ws = runtime.workspace_root().to_path_buf();
        let pdf_path = ws.join("itinerary.pdf");
        let img_path = ws.join("map.png");
        std::fs::write(&pdf_path, b"%PDF-1.4\n").unwrap();
        std::fs::write(
            &img_path,
            base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
            )
            .unwrap(),
        )
        .unwrap();

        let sid = create_session(&server.client, None, Some("Attachments Test")).await;
        let mut bad = ChatSubmission::new("check".into(), "check".into());
        bad.attachments.push(crate::runtime::conversation::AttachmentRef {
            path: ws.join("missing.pdf").to_string_lossy().into_owned(),
            name: String::new(),
            mime_type: None,
            size_bytes: None,
            is_image: false,
        });
        assert!(server.client.submit_chat(&sid, &bad).await.err().unwrap().to_string().contains("400"));

        let mut good = ChatSubmission::new(String::new(), String::new());
        good.attachments = vec![
            crate::runtime::conversation::AttachmentRef {
                path: pdf_path.to_string_lossy().into_owned(),
                name: String::new(),
                mime_type: None,
                size_bytes: None,
                is_image: false,
            },
            crate::runtime::conversation::AttachmentRef {
                path: img_path.to_string_lossy().into_owned(),
                name: String::new(),
                mime_type: None,
                size_bytes: None,
                is_image: true,
            },
        ];
        match server.client.submit_chat(&sid, &good).await.unwrap() {
            ChatResponse::Stream { mut events, .. } => {
                let _ = drain_events(&mut events).await;
                events.shutdown().await;
            }
            _ => panic!("expected live stream"),
        }
        let snap = server.client.session(&sid).await.unwrap();
        match &snap.conversations[0].items[0].content {
            crate::runtime::conversation::ConversationItemContent::UserMessage { text, attachments } => {
                assert!(text.is_empty());
                assert_eq!(attachments.len(), 2);
                assert_eq!(attachments[0].name, "itinerary.pdf");
                assert_eq!(attachments[0].mime_type.as_deref(), Some("application/pdf"));
                assert_eq!(attachments[1].name, "map.png");
                assert_eq!(attachments[1].mime_type.as_deref(), Some("image/png"));
                assert!(attachments[1].is_image);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_get_and_post_mask_keys_validate_and_preserve_existing_secret() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let config_path = std::path::PathBuf::from(&runtime.paths().config);
        let mut disk: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        disk["llm"]["providers"]["openai"]["apiKey"] = json!("sk-secret-key-9876");
        std::fs::write(&config_path, serde_json::to_string_pretty(&disk).unwrap()).unwrap();

        let initial: SettingsSnapshot = server.client.get_json("/v1/settings", &[]).await.unwrap();
        let openai = initial.providers.iter().find(|p| p.id == "openai").unwrap();
        assert!(openai.has_api_key);
        assert_eq!(openai.api_key_masked.as_deref(), Some("••••9876"));
        assert!(!serde_json::to_string(&initial).unwrap().contains("sk-secret-key-9876"));

        let res: UpdateSettingsResponse = server
            .client
            .post_json("/v1/settings", &UpdateSettingsRequest { appearance: Some("dark".into()), ..Default::default() })
            .await
            .unwrap();
        assert!(res.saved && !res.restart_required && res.settings.appearance == "dark");
        assert!(std::fs::read_to_string(&config_path).unwrap().contains("sk-secret-key-9876"));
        assert_eq!(std::fs::metadata(&config_path).unwrap().permissions().mode() & 0o777, 0o600);

        assert!(server
            .client
            .post_json::<UpdateSettingsResponse, _>(
                "/v1/settings",
                &UpdateSettingsRequest { appearance: Some("neon".into()), ..Default::default() },
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("400"));

        let mut patches = std::collections::HashMap::new();
        patches.insert(
            "openai".to_string(),
            ProviderSettingsPatch {
                base_url: Some(Some("https://example.invalid/v1".to_string())),
                ..Default::default()
            },
        );
        let res2: UpdateSettingsResponse = server
            .client
            .post_json("/v1/settings", &UpdateSettingsRequest { providers: patches, ..Default::default() })
            .await
            .unwrap();
        assert!(res2.saved && !res2.restart_required);
        assert!(!serde_json::to_string(&res2).unwrap().contains("sk-secret-key-9876"));
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn skipped_setup_runtime_starts_and_configures_provider_live_via_settings() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        crate::daemon::setup::persist_skip_setup(&paths).unwrap();
        assert!(crate::daemon::setup::runtime_configuration_ready(&paths));

        let runtime = Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap());
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let status: ControlStatus = server.client.get_json("/v1/setup/status", &[]).await.unwrap();
        assert!(!status.needs_setup);
        assert!(server.client.bootstrap().await.unwrap().chat_route.is_none());

        let mut patches = std::collections::HashMap::new();
        patches.insert(
            "openrouter".to_string(),
            ProviderSettingsPatch { api_key: Some("sk-live-configured-1234".into()), ..Default::default() },
        );
        let res: UpdateSettingsResponse = server
            .client
            .post_json("/v1/settings", &UpdateSettingsRequest { providers: patches, ..Default::default() })
            .await
            .unwrap();
        assert!(res.saved && !res.restart_required);
        let expected_model = crate::transport::setup::default_model_for(ProviderId::OpenRouter);
        let route = res.settings.chat_route.expect("auto-populated chat route");
        assert_eq!(route.provider, "openrouter");
        assert_eq!(route.model, expected_model);

        let skip_again: SetupResponse = server.client.post_json("/v1/setup/skip", &json!({})).await.unwrap();
        assert!(skip_again.saved && !skip_again.restart_required);
        let kept = server.client.bootstrap().await.unwrap().chat_route.unwrap();
        assert_eq!(kept.model, expected_model);
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[test]
    fn apply_chat_route_update_preserves_independent_routes_and_only_adjusts_trust_broken_memory_routes() {
        let mut empty = json!({});
        let req = ModelRouteRequest {
            provider: "openrouter".into(),
            model: "m1".into(),
            reasoning_effort: None,
        };
        apply_chat_route_update(empty.as_object_mut().unwrap(), false, &req).unwrap();
        for role in ["chat", "general", "memory_dream", "memory_lawyer"] {
            assert_eq!(empty["routing"][role]["provider"], "openrouter");
            assert_eq!(empty["routing"][role]["model"], "m1");
        }

        let mut llm = json!({
            "memoryInference": { "trustedProviders": ["anthropic"] },
            "routing": {
                "chat": { "provider": "openai", "model": "old" },
                "general": { "provider": "anthropic", "model": "claude" },
                "memory_dream": { "provider": "openai", "model": "dream-old" },
                "memory_lawyer": { "provider": "anthropic", "model": "claude-law" }
            }
        });
        let next = ModelRouteRequest {
            provider: "openrouter".into(),
            model: "new-chat".into(),
            reasoning_effort: None,
        };
        apply_chat_route_update(llm.as_object_mut().unwrap(), true, &next).unwrap();
        assert_eq!(llm["routing"]["general"]["provider"], "anthropic");
        assert_eq!(llm["routing"]["memory_lawyer"]["provider"], "anthropic");
        assert_eq!(llm["routing"]["memory_dream"]["provider"], "openrouter");
        assert_eq!(llm["routing"]["memory_dream"]["model"], "new-chat");
    }
}
