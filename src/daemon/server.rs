use crate::agent::types::AgentEvent;
use crate::daemon::protocol::{
    capability_matches, deserialize_double_option, ChatNewRequest, CreateProjectRequest, DaemonBootstrap, DaemonEvent,
    DaemonEventPayload, ForkSessionRequest, LimitQuery, ModelRouteRequest, ModelSummary,
    ProviderSettingsView, ProviderSummary, SessionHistoryRequest,
    SessionHistoryResponse, SessionPageQuery, SessionSnapshot, SessionTopicsResponse,
    SettingsSnapshot, ToolExecuteRequest, ToolExecuteResponse, UpdateProjectRequest,
    UpdateSessionRequest, UpdateSettingsRequest, UpdateSettingsResponse, UpdateTopicRequest,
    WorkspaceFiles, WorkspaceFilesQuery,
    DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER,
    MEMORY_OPERATOR_CAPABILITY_HEADER,
};
use crate::llm::types::{ChatContentPart, ProviderId, TaskType};
use crate::runtime::chat_runtime::{Runtime, SessionAgent};
use crate::runtime::context::DirectToolRecord;
use crate::runtime::control_events::SESSION_LIST_LIMIT;
use crate::runtime::graph::journal::Stored;
use crate::runtime::graph::model::GraphRun;
use crate::runtime::graph::redaction::redact_public_json;
use crate::runtime::graph::EffectResolution;
use crate::tools::types::{ToolInvocationContext, ToolResult};
use anyhow::Context;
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
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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
const DEFAULT_GRAPH_LIST_LIMIT: usize = 20;
const MAX_GRAPH_LIST_LIMIT: usize = 100;
const DEFAULT_GRAPH_EVENT_LIMIT: usize = 100;
const MAX_GRAPH_EVENT_LIMIT: usize = 500;
const DEFAULT_GRAPH_RECORD_LIMIT: usize = 256;
const MAX_GRAPH_RECORD_LIMIT: usize = 512;
const MAX_GRAPH_ID_BYTES: usize = 256;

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
    /// Maps a context-store refusal found anywhere in `error`'s chain to the
    /// status a client can act on; anything else is internal.
    pub(super) fn context(operation: &str, error: &anyhow::Error) -> Self {
        use mmdb::context::{ContextError, SessionState, TurnViolation};
        let Some(refusal) = error.chain().find_map(|cause| cause.downcast_ref::<ContextError>()) else {
            return Self::internal(operation, error);
        };
        let status = match refusal {
            ContextError::NotFound(_)
            | ContextError::Unavailable(_)
            | ContextError::SessionInactive { state: SessionState::Purged { .. }, .. } => StatusCode::NOT_FOUND,
            ContextError::InvalidInput(_) => StatusCode::BAD_REQUEST,
            ContextError::AccessDenied => StatusCode::FORBIDDEN,
            ContextError::RevisionConflict { .. }
            | ContextError::IdempotencyConflict
            | ContextError::Expired(_)
            | ContextError::SessionInactive { .. }
            | ContextError::TurnStillOpen(_)
            | ContextError::Turn(TurnViolation::SessionBusy { .. }) => StatusCode::CONFLICT,
            _ => return Self::internal(operation, error),
        };
        let mut body = json!({ "ok": false, "error": sanitize_error_str(&refusal.to_string()) });
        if let ContextError::RevisionConflict { expected, actual } = refusal {
            body["expectedRevision"] = (*expected).into();
            body["currentRevision"] = (*actual).into();
        }
        Self(status, body)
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

fn validate_identifier(label: &str, value: &str) -> Result<(), ApiError> {
    validate_text(label, value, MAX_GRAPH_ID_BYTES)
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
        "sessionId": stored.value.session_id,
        "parentRunId": stored.value.parent_run_id,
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
    #[serde(default, rename = "topicId", alias = "topic_id")]
    topic_id: Option<miumiu_core::TopicId>,
    #[serde(default, rename = "replyToItemId", alias = "reply_to_item_id")]
    reply_to_item_id: Option<String>,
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
        super::setup::validate_runtime_configuration(runtime.paths()).is_err(),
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
    if super::setup::validate_runtime_configuration(runtime.paths()).is_err() {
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
    let default_session = runtime.default_session().await.context("open the default session")?;
    Ok(DaemonBootstrap {
        api_version: DAEMON_API_VERSION,
        process_id: std::process::id(),
        bundle_name: runtime.bundle_name().to_string(),
        compiled_features: runtime.compiled_features().iter().map(|id| (*id).into()).collect(),
        data_root: runtime.paths().root.clone(),
        workspace_root: runtime.workspace_root().to_string_lossy().into_owned(),
        default_session_id: default_session.session_id().to_string(),
        feature_snapshot: runtime.feature_snapshot().clone(),
        tools: default_session.agent.tool_definitions(),
        projects: runtime.store.list_projects().await.context("list bootstrap projects")?,
        sessions: runtime.store.list_chat_sessions(SESSION_LIST_LIMIT).await.context("list bootstrap sessions")?,
        providers,
        models: build_model_summaries(runtime, None),
        chat_route: runtime.llm_registry.route_for(TaskType::Chat),
        metrics: runtime.metrics.snapshot(),
        mcp,
        skills: runtime.skills().to_vec(),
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
    // An expired session has no content left to show, and is not loaded.
    if let mmdb::context::SessionState::Expired { at_ms } = runtime
        .context
        .session_state(&session_id)
        .await
        .map_err(|e| ApiError::context("sessionState", &e))?
    {
        runtime
            .store
            .get_chat_session_summary(&session_id)
            .await
            .map_err(|e| ApiError::internal("openSession", &e))?
            .ok_or_else(|| ApiError::not_found("unknown session"))?;
        return Ok(Json(SessionSnapshot {
            session_id,
            conversations: Vec::new(),
            tools: Vec::new(),
            next_cursor: None,
            expired_at_ts: Some(at_ms.max(0) as u64),
        }));
    }
    let session = open_session(&runtime, &session_id).await?;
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

/// An existing session, loaded on demand; never creates one (404 for unknown ids).
pub(super) async fn open_session(runtime: &Runtime, session_id: &str) -> Result<Arc<SessionAgent>, ApiError> {
    runtime
        .open_session(session_id)
        .await
        .map_err(|e| ApiError::graph("openSession", &e))?
        .ok_or_else(|| ApiError::not_found("unknown session"))
}

async fn open_history_session(
    runtime: &Runtime,
    session_id: &str,
    create_if_stored: bool,
) -> Result<Arc<SessionAgent>, ApiError> {
    if !create_if_stored {
        return runtime
            .get_session(session_id)
            .await
            .ok_or_else(|| ApiError::not_found("unknown session"));
    }
    open_session(runtime, session_id).await
}

/// Refuses a write into a session that has ended: 404 once purged, 409 once
/// expired, the same answer mmdb would give the write itself.
async fn require_active_session(runtime: &Runtime, session_id: &str) -> Result<(), ApiError> {
    use mmdb::context::{ContextError, SessionState};
    match runtime.context.session_state(session_id).await {
        Ok(SessionState::Active) => Ok(()),
        Ok(state) => {
            let refusal = ContextError::SessionInactive { session: session_id.to_owned(), state };
            Err(ApiError::context("sessionState", &refusal.into()))
        }
        Err(error) => Err(ApiError::context("sessionState", &error)),
    }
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
    require_active_session(&runtime, &session_id).await?;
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
    require_active_session(&runtime, &session_id).await?;
    let _guard = lock_session_history(&session)?;
    match request {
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
            runtime.control_events().sessions_changed().await;
            Ok(Json(SessionHistoryResponse { removed_messages: removed }))
        }
    }
}

async fn fork_session_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    OptionalJson(request): OptionalJson<ForkSessionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    // An ended session has nothing left to copy.
    require_active_session(&runtime, &session_id).await?;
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
    runtime.control_events().sessions_changed().await;
    Ok((StatusCode::CREATED, Json(summary)))
}

async fn execute_tool_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<ToolExecuteRequest>,
) -> Result<Json<ToolExecuteResponse>, ApiError> {
    validate_identifier("operationId", &request.operation_id)?;
    let session = open_history_session(&runtime, &request.session_id, false).await?;
    require_active_session(&runtime, &request.session_id).await?;
    let _operation_guard = session.lock_operation().await;
    execute_tool_request(&runtime, &session, request)
        .await
        .map(Json)
}

/// A direct tool call is a turn of its own, under the operation id as its run.
/// The request digest guards the id; history decides the rest: an operation
/// whose call was never recorded never ran and dispatches now, and one that
/// ended returns the result it recorded (an unknown outcome when it was cut off).
async fn execute_tool_request(
    runtime: &Runtime,
    session: &SessionAgent,
    request: ToolExecuteRequest,
) -> Result<ToolExecuteResponse, ApiError> {
    claim_operation(runtime, "daemon.tool_operations", &request.operation_id, &request)
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    let features = session.feature_snapshot();
    let run = crate::runtime::run::RunContext::external(&request.session_id, &request.operation_id, features);
    match runtime
        .context
        .direct_tool_record(&run)
        .await
        .map_err(|e| ApiError::internal("loadToolOperation", &e))?
    {
        DirectToolRecord::NotStarted => {}
        DirectToolRecord::Ended(result) => {
            return Ok(ToolExecuteResponse { operation_id: request.operation_id, result });
        }
        DirectToolRecord::Taken => {
            return Err(ApiError::conflict("operationId names another run in this session"));
        }
    }
    let snapshot = session
        .frozen_tool_snapshot(None)
        .map_err(|e| ApiError::internal("freezeWorkspaceTools", &e))?;
    let Some(tool) = snapshot.get(&request.tool) else {
        return Ok(ToolExecuteResponse {
            operation_id: request.operation_id,
            result: ToolResult::rejected(format!("tool is not available in this feature scope: {}", request.tool)),
        });
    };
    // Refused while another turn is open in the session (409): a session
    // holds one open turn at a time. Nothing is recorded, so the tool has
    // not run and the same operation may be sent again once that turn ends.
    // A turn this request opens and does not end (it is dropped mid-tool, or
    // the result cannot be written) closes itself as interrupted.
    let turn = runtime
        .context
        .begin_direct_tool(&run, &request.tool, &request.input, tool.effect)
        .await
        .map_err(|e| ApiError::context("recordToolStart", &e))?;
    let context = ToolInvocationContext::new(session.feature_scope(), features)
        .with_run(run.clone())
        .with_invocation_id(&request.operation_id);
    let result = snapshot.execute(&request.tool, &request.input, &context).await;
    turn.end(&result).await.map_err(|e| ApiError::internal("recordToolEnd", &e))?;
    Ok(ToolExecuteResponse { operation_id: request.operation_id, result })
}

/// Binds `operation_id` to this request's digest; another request with the
/// same id is refused.
fn claim_operation(
    runtime: &Runtime,
    namespace: &str,
    operation_id: &str,
    request: &impl Serialize,
) -> anyhow::Result<()> {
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
        Ok(_) => Ok(()),
        Err(error) => {
            if let Some(previous) = state.get(namespace, operation_id)? {
                anyhow::ensure!(
                    previous.value == value,
                    "operationId belongs to another request"
                );
                Ok(())
            } else {
                Err(error.into())
            }
        }
    }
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
    Ok(Json(super::protocol::RecentLogs { turns }))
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

async fn broadcast_projects(runtime: &Runtime) {
    if let Ok(projects) = runtime.store.list_projects().await {
        runtime.control_events().emit(DaemonEventPayload::ProjectsChanged(projects));
    }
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
    runtime.control_events().sessions_changed().await;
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
    runtime.control_events().sessions_changed().await;
    Ok(Json(summary))
}

async fn list_session_topics_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
) -> Result<Json<SessionTopicsResponse>, ApiError> {
    validate_identifier("sessionId", &session_id)?;
    let _session = open_session(&runtime, &session_id).await?;
    runtime
        .topics()
        .list_topics(&session_id)
        .map(Json)
        .map_err(|e| ApiError::internal("listSessionTopics", &e))
}

async fn update_session_topic_handler(
    State(runtime): State<Arc<Runtime>>,
    Path((session_id, topic_id_raw)): Path<(String, String)>,
    Json(request): Json<UpdateTopicRequest>,
) -> Result<Json<miumiu_contracts::topic::TopicRecord>, ApiError> {
    validate_identifier("sessionId", &session_id)?;
    let topic_id = topic_id_raw
        .parse::<miumiu_core::TopicId>()
        .map_err(|e| ApiError::bad_request(format!("invalid topicId: {e}")))?;
    if let Some(ref title) = request.title {
        if title.trim().is_empty() {
            return Err(ApiError::bad_request("topic title must not be empty"));
        }
    }
    let project_id = match request.project_id {
        Some(Some(pid)) => {
            let trimmed = pid.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                let exists = runtime
                    .store
                    .get_project(trimmed)
                    .await
                    .map_err(|e| ApiError::internal("loadTopicProject", &e))?
                    .is_some();
                if !exists {
                    return Err(ApiError::not_found(format!("unknown project {trimmed}")));
                }
                Some(Some(trimmed.to_string()))
            }
        }
        Some(None) => Some(None),
        None => None,
    };
    let workspace_root = match request.workspace_root {
        Some(Some(root)) => {
            let trimmed = root.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                let canonical = crate::runtime::config::validate_workspace_root(trimmed)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                Some(Some(canonical.to_string_lossy().into_owned()))
            }
        }
        Some(None) => Some(None),
        None => None,
    };
    let patch = crate::runtime::topic::TopicPatch {
        title: request.title,
        project_id,
        workspace_root,
        status: request.status,
    };
    let updated = runtime
        .topics()
        .patch_topic(&session_id, topic_id, patch)
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("does not belong") {
                ApiError::not_found(msg)
            } else {
                ApiError::bad_request(msg)
            }
        })?;
    Ok(Json(updated))
}

async fn workspace_files_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<WorkspaceFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    // Matching happens during the walk, so the result cap applies to matches, not to
    // the first files walked (a large repository would otherwise hide later matches).
    fn collect(root: &std::path::Path, dir: &std::path::Path, depth: usize, needle: Option<&str>, out: &mut Vec<String>) {
        if depth > 16 || out.len() >= MAX_WORKSPACE_FILES {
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
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    if needle.is_none_or(|n| rel.to_lowercase().contains(n)) && out.len() < MAX_WORKSPACE_FILES {
                        out.push(rel);
                    }
                }
            } else if ft.is_dir()
                && !matches!(name.as_str(), "target" | "node_modules" | "dist" | "build" | "coverage")
            {
                dirs.push(path);
            }
        }
        dirs.sort();
        for dir in dirs {
            collect(root, &dir, depth + 1, needle, out);
        }
    }
    const MAX_WORKSPACE_FILES: usize = 5_000;

    let root = if let Some(tid_raw) = query
        .topic_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sid = query
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::bad_request("topicId requires sessionId"))?;
        let topic_id = tid_raw
            .parse::<miumiu_core::TopicId>()
            .map_err(|e| ApiError::bad_request(format!("invalid topicId: {e}")))?;
        let (ws, _) = crate::runtime::topic::resolve_effective_workspace_and_project(
            runtime.topics(),
            &runtime.store,
            sid,
            Some(topic_id),
        )
        .map_err(|e| ApiError::internal("loadTopicWorkspace", &e))?;
        ws.unwrap_or_else(|| runtime.workspace_root().to_path_buf())
    } else if let Some(pid) = query.project_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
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

    let needle = query.query.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase);
    let mut files = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        collect(&root, &root, 0, needle.as_deref(), &mut files);
        files
    })
    .await
    .map_err(|e| ApiError::internal("walkWorkspace", &anyhow::anyhow!(e)))?;
    files.sort();
    files.dedup();
    if let Some(limit) = query.limit {
        files.truncate(limit.min(MAX_WORKSPACE_FILES));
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
    let language = plugin_config::read_configured_language(runtime.paths()).unwrap_or_default();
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
                default_model: meta.default_model.to_string(),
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
        language,
        keymap: raw_disk.and_then(|mut disk| {
            serde_json::from_value(disk.get_mut("desktop")?.get_mut("keymap")?.take()).ok()
        }),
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
        let provider_entry = llm.get("providers").and_then(Value::as_object).and_then(|map| map.get(key));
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
            .is_some_and(|name| std::env::var(name).is_ok_and(|v| !v.is_empty()));
        if has_config_key || has_env_key {
            return Some(*pid);
        }
    }
    None
}

fn apply_chat_route_update(
    llm: &mut serde_json::Map<String, Value>,
    route: &ModelRouteRequest,
) -> anyhow::Result<()> {
    let canonical_provider = ProviderId::from_route_name(&route.provider)
        .map(|p| p.as_route_name().to_string())
        .unwrap_or_else(|| route.provider.clone());
    let model_id = route.model.trim().to_string();

    let routing = super::setup::ensure_obj(llm, "routing", "llm.routing")?;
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
    if !routing.contains_key("general") {
        routing.insert(
            "general".into(),
            json!({ "provider": canonical_provider, "model": model_id }),
        );
    }
    Ok(())
}

fn resolve_compiled_provider(allowed: &[ProviderId], raw_id: &str) -> Result<ProviderId, ApiError> {
    let pid = ProviderId::from_route_name(raw_id)
        .ok_or_else(|| ApiError::bad_request(format!("unknown provider `{raw_id}`")))?;
    if !allowed.contains(&pid) {
        return Err(ApiError::bad_request(format!("provider `{raw_id}` is not compiled in this bundle")));
    }
    Ok(pid)
}

async fn settings_update_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<UpdateSettingsRequest>,
) -> Result<Json<UpdateSettingsResponse>, ApiError> {
    if let Some(ref appearance) = request.appearance {
        if !matches!(appearance.as_str(), "system" | "light" | "dark") {
            return Err(ApiError::bad_request(format!(
                "appearance must be 'system', 'light', or 'dark', got '{appearance}'"
            )));
        }
    }
    let validated_workspace = match &request.workspace_root {
        Some(Some(root)) => Some(Some(
            crate::runtime::config::validate_workspace_root(root)
                .map_err(|e| ApiError::bad_request(e.to_string()))?,
        )),
        Some(None) => Some(None),
        None => None,
    };
    let allowed_providers = super::setup::setup_providers();
    let mut normalized_providers = Vec::with_capacity(request.providers.len());
    for (raw_id, patch) in &request.providers {
        normalized_providers.push((resolve_compiled_provider(&allowed_providers, raw_id)?, patch.clone()));
    }
    normalized_providers.sort_by_key(|(pid, patch)| {
        let supplied_key = patch.api_key.as_deref().is_some_and(|s| !s.trim().is_empty());
        (!supplied_key, pid.as_route_name())
    });
    if let Some(ref route) = request.chat_route {
        resolve_compiled_provider(&allowed_providers, &route.provider)?;
        if route.model.trim().is_empty() {
            return Err(ApiError::bad_request("chatRoute.model must not be empty"));
        }
    }

    let providers_changed = !normalized_providers.is_empty();
    let mut workspace_changed = false;
    let runtime_root = runtime.workspace_root().to_path_buf();
    super::setup::update_config_json(runtime.paths(), true, |root, _| {
        if let Some(keymap) = &request.keymap {
            let desktop = super::setup::ensure_obj(root, "desktop", "desktop configuration")?;
            let value = serde_json::to_value(keymap)?;
            if value.as_array().is_some_and(|sections| !sections.is_empty()) {
                desktop.insert("keymap".into(), value);
            } else {
                desktop.remove("keymap");
            }
        }
        if let Some(ref appearance) = request.appearance {
            super::setup::ensure_obj(root, "desktop", "desktop configuration")?.insert("appearance".into(), json!(appearance));
        }
        if let Some(language) = request.language {
            super::setup::ensure_obj(root, "desktop", "desktop configuration")?.insert("language".into(), json!(language));
        }
        if let Some(ref target) = validated_workspace {
            match target {
                Some(canonical) => {
                    workspace_changed = canonical.as_path() != runtime_root.as_path();
                    root.insert("workspaceRoot".into(), json!(canonical.to_string_lossy().into_owned()));
                }
                None => {
                    workspace_changed = root.remove("workspaceRoot").and_then(|v| v.as_str().map(|s| !s.trim().is_empty())).unwrap_or(false);
                }
            }
        }
        if providers_changed || request.chat_route.is_some() {
            let llm = super::setup::ensure_obj(root, "llm", "llm configuration")?;
            if providers_changed {
                let providers = super::setup::ensure_obj(llm, "providers", "llm.providers")?;
                for (pid, patch) in &normalized_providers {
                    let entry = super::setup::ensure_obj(providers, pid.as_route_name(), "provider entry")?;
                    if !pid.uses_subscription() {
                        if patch.clear_api_key {
                            entry.remove("apiKey");
                        } else if let Some(trimmed) = patch.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            entry.insert("apiKey".into(), json!(trimmed));
                        }
                        if let Some(ref base_url) = patch.base_url {
                            match base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                Some(url) => { entry.insert("baseUrl".into(), json!(url)); }
                                None => { entry.remove("baseUrl"); }
                            }
                        }
                    }
                }
                for (pid, patch) in &normalized_providers {
                    let key = pid.as_route_name();
                    if let Some(enabled) = patch.enabled {
                        if let Some(Value::Array(disabled)) = llm.get_mut("disabled_providers") {
                            disabled.retain(|v| v.as_str() != Some(key));
                            if !enabled { disabled.push(json!(key)); }
                        } else if !enabled {
                            llm.insert("disabled_providers".into(), json!([key]));
                        }
                        if let Some(Value::Array(allow)) = llm.get_mut("enabled_providers") {
                            allow.retain(|v| v.as_str() != Some(key));
                            if enabled { allow.push(json!(key)); }
                        }
                    }
                }
            }
            let has_existing_routes = llm.get("routing").and_then(Value::as_object).is_some_and(|r| !r.is_empty());
            if let Some(ref route) = request.chat_route {
                apply_chat_route_update(llm, route)?;
            } else if providers_changed && !has_existing_routes {
                if let Some(pid) = first_authenticated_patched_provider(llm, &normalized_providers) {
                    let model_id = pid.meta().default_model;
                    let routing = super::setup::ensure_obj(llm, "routing", "llm.routing")?;
                    for task in ["chat", "general"] {
                        routing.insert(task.into(), json!({ "provider": pid.as_route_name(), "model": model_id }));
                    }
                }
            }
        }
        Ok(())
    })
    .map_err(|error| ApiError::bad_request(sanitize_error(&error)))?;

    let mut restart_required = workspace_changed;
    if (providers_changed || request.chat_route.is_some())
        && runtime.reload_llm_config(request.chat_route.is_none()).is_err()
    {
        restart_required = true;
    }

    Ok(Json(UpdateSettingsResponse {
        saved: true,
        restart_required,
        settings: build_settings_snapshot(&runtime),
    }))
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
    let session = open_session(&runtime, &session_id).await?;
    let mut conversation = session.subscribe_conversation();
    let mut presentations = runtime.context.subscribe_presentations();
    let mut topics = runtime.topics().subscribe();
    let mut control = runtime.control_events().subscribe();
    let mut approvals = super::harness::ApprovalFeed::subscribe(&runtime);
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
            // The error the harness view last failed with, logged once until it changes.
            let mut unreadable = None;
            loop {
                let step = tokio::select! {
                    _ = refresh.tick(), if query.harness => {
                        // A view that can't be read skips this tick and keeps the
                        // stream: its other events still flow, the next tick reads again.
                        let view = match super::harness::current_session(&owner, _session_guard.session_id()) {
                            Ok(view) => view,
                            Err(error) => {
                                let error = format!("{error:#}");
                                if unreadable.as_ref() != Some(&error) {
                                    tracing::warn!(%error, "reading session harness projection; retrying every second");
                                }
                                unreadable = Some(error);
                                continue;
                            }
                        };
                        unreadable = None;
                        let token = (
                            view.draft.as_ref().map(|d| d.live_sequence),
                            view.settings.clone(),
                            view.latest.as_ref().map(|v| (v.run_id.clone(), v.cursor)),
                            view.queued.iter().map(|q| (q.receipt.sequence, q.waits_for.clone())).collect::<Vec<_>>(),
                            view.awaiting_reconciliation.clone(),
                            view.awaiting_projection.clone(),
                        );
                        if previous.as_ref() == Some(&token) { continue; }
                        previous = Some(token);
                        BroadcastStep::Emit(DaemonEventPayload::HarnessChanged(view))
                    }
                    _ = tx.closed() => break,
                    e = conversation.recv() => map_broadcast(e, |v| Some(DaemonEventPayload::Conversation(v))),
                    e = presentations.recv() => map_broadcast(e, |v| (v.session_id() == _session_guard.session_id()).then_some(DaemonEventPayload::Conversation(v))),
                    e = topics.recv() => map_broadcast(e, |v| (v.session_id == _session_guard.session_id()).then_some(DaemonEventPayload::TopicUpdated(v))),
                    e = control.recv() => map_broadcast(e, Some),
                    e = approvals.recv() => map_broadcast(e, |event| Some(event.payload_for(_session_guard.session_id()))),
                };
                let payload = match step {
                    BroadcastStep::Emit(p) => p,
                    BroadcastStep::Skip => continue,
                    BroadcastStep::Closed => break,
                };
                // A finished turn changes the session's title, preview, count and
                // status, so the session list the client shows follows it.
                let turn_finished = matches!(
                    &payload,
                    DaemonEventPayload::Conversation(crate::runtime::conversation::ConversationEvent::TurnCompleted { .. })
                );
                // An approval of this session changes the list every client
                // counts too.
                let listed = matches!(
                    &payload,
                    DaemonEventPayload::ApprovalRequested(_) | DaemonEventPayload::ApprovalResolved(_)
                );
                let mut payloads = vec![payload];
                if listed {
                    payloads.push(DaemonEventPayload::ApprovalsChanged);
                }
                if turn_finished {
                    match owner.store.list_chat_sessions(SESSION_LIST_LIMIT).await {
                        Ok(sessions) => payloads.push(DaemonEventPayload::SessionsChanged(sessions)),
                        Err(error) => tracing::warn!(%error, "listing sessions after a finished turn"),
                    }
                }
                let mut closed = false;
                for payload in payloads {
                    sequence = sequence.saturating_add(1);
                    let event = presentation::runtime_event(sequence, payload);
                    let Ok(data) = serde_json::to_string(&event) else { continue };
                    if tx.send(Ok(Event::default().event("runtime").data(data))).await.is_err() {
                        closed = true;
                        break;
                    }
                }
                if closed {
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
        .keys()
        .map(|feature| feature.as_str())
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
    runtime.control_events().sessions_changed().await;
    Ok(Json(json!({ "ok": true, "sessionId": id, "session": summary })))
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> anyhow::Result<()> {
    headers.insert(
        HeaderName::from_bytes(name.as_bytes())?,
        HeaderValue::from_str(value)?,
    );
    Ok(())
}

async fn context_read_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<crate::runtime::context::ContextReadRequest>,
) -> Result<impl IntoResponse, ApiError> {
    runtime.context.read_context(request).await.map(Json).map_err(|e| {
        if e.chain().any(|cause| cause.is::<mmdb::context::ContextError>()) {
            ApiError::context("readContext", &e)
        } else {
            ApiError::graph("readContext", &e)
        }
    })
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
    let waited = runtime
        .graph_engine()
        .ok()
        .and_then(|graph| graph.store().get_run(&run_id).ok().flatten())
        .is_some_and(|stored| super::harness::graph_waits_for_owner(&stored.value));
    let run = runtime
        .run_graph_op(run_id, f)
        .await
        .map_err(|e| ApiError::graph(op_name, &e))?;
    if waited || super::harness::graph_waits_for_owner(&run) {
        runtime.control_events().emit(DaemonEventPayload::ApprovalsChanged);
    }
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
    resolve_graph_approval(&runtime, run_id, body.approved, body.payload).await
}

/// Answers the approval node graph run `run_id` stopped at.
pub(super) async fn resolve_graph_approval(
    runtime: &Runtime,
    run_id: String,
    approved: bool,
    payload: Value,
) -> Result<Json<Value>, ApiError> {
    run_graph_op_response(runtime, run_id, "resolveApproval", move |e, id| async move {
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

async fn chat_handler(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    Json(body): Json<ChatRequest>,
) -> Response {
    let Some(session_id) = body.session_id.filter(|id| !id.is_empty()) else {
        return ApiError::bad_request("missing sessionId — call POST /chat/new first").into_response();
    };
    let session = match open_session(&runtime, &session_id).await {
        Ok(session) => session,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_active_session(&runtime, &session_id).await {
        return error.into_response();
    }
    let message_id = body.message_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let request_id = uuid::Uuid::new_v4().to_string();
    tracing::info!(request_id = %request_id, session_id = %session_id, "chat request received");

    let (resolved_attachments, attachment_parts) = match resolve_chat_attachments(&body.attachments) {
        Ok(resolved) => resolved,
        Err(error) => return ApiError::bad_request(error).into_response(),
    };
    let fallback_message = body.message.unwrap_or_default();
    let canonical_message = body.canonical_message.unwrap_or_else(|| fallback_message.clone());
    let model_message = body.model_message.unwrap_or_else(|| canonical_message.clone());
    if canonical_message.is_empty() && model_message.is_empty() && fallback_message.is_empty() && resolved_attachments.is_empty() {
        return ApiError::bad_request("missing message").into_response();
    }

    use crate::harness::inbox::{self, InputKind};
    let (kind, harness, display_text) = (body.input_kind, body.harness, canonical_message.clone());
    let image_parts: Vec<ChatContentPart> = attachment_parts.iter().filter(|p| matches!(p, ChatContentPart::Image { .. })).cloned().collect();
    let mut canonical_parts = if canonical_message.is_empty() { attachment_parts.clone() } else { vec![ChatContentPart::text(canonical_message)] };
    if !canonical_parts.is_empty() && !display_text.is_empty() {
        canonical_parts.extend(image_parts);
    }
    let mut model_parts = if model_message.is_empty() { Vec::new() } else { vec![ChatContentPart::text(model_message)] };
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
                return ApiError(StatusCode::CONFLICT, json!({ "code": "idempotency_conflict" })).into_response();
            }
            Err(error) => return ApiError::internal("chatReceipt", &error).into_response(),
        }
    }
    match crate::runtime::chat_requests::lookup(&state, &session_id, &message_id, &digest) {
        Ok(Some(receipt)) => return replay_chat_receipt(&runtime, &session, receipt).await,
        Ok(None) => {}
        Err(error) => {
            return ApiError(StatusCode::CONFLICT, json!({ "code": "idempotency_conflict", "error": error.to_string() })).into_response();
        }
    }
    let decision = match session
        .route_inbound_topic(&display_text, body.topic_id, body.reply_to_item_id.clone())
        .await
    {
        Ok(decision) => decision,
        Err(error) => return ApiError::bad_request(error.to_string()).into_response(),
    };
    let mut prepared = session.prepare_turn_with_attachments(display_text, canonical_parts.clone(), resolved_attachments);
    prepared.bind_request_id(request_id.clone());
    prepared.bind_harness(harness.clone());
    prepared.bind_topic(decision.clone(), body.reply_to_item_id.clone());
    let receipt = crate::runtime::chat_requests::ChatRequestReceipt {
        schema_version: 1,
        session_id: session_id.clone(),
        message_id: message_id.clone(),
        request_id: request_id.clone(),
        run: prepared.run_context().clone(),
        content_digest: digest,
    };
    let receipt_only = headers.get("prefer").and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|p| p.trim().eq_ignore_ascii_case("respond-async")));
    let admitted = match inbox::enqueue_with_anchors(
        super::HumanMessageOrigin(()),
        &state,
        kind,
        receipt.clone(),
        canonical_parts,
        model_parts,
        harness,
        Some(decision.focus_topic_id),
        body.reply_to_item_id,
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
    if kind != InputKind::Followup {
        let mut response = (StatusCode::ACCEPTED, Json(json!({ "input": input.receipt }))).into_response();
        let _ = insert_header(response.headers_mut(), DAEMON_REQUEST_ID_HEADER, &input.receipt.request_id);
        if kind == InputKind::Steer && admitted.fresh {
            let wake = session.subscribe_queue();
            runtime.spawn_tracked(async move {
                if let Err(e) = session.run_queued(prepared, input, stop, wake).await {
                    tracing::warn!(error = %e, "queued steering turn stopped");
                }
            }).await;
        }
        return response;
    }
    let wake = session.subscribe_queue();
    let accepted = receipt_only.then(|| json!({ "request": receipt, "input": input.receipt, "phase": "accepted" }));
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let (run_id, subscriber, transport_context) = (prepared.run_context().run_id.clone(), prepared.subscribe(), runtime.context.clone());
    let preview_owner = headers.get("x-miumiu-harness-drafts").is_some_and(|v| v == "1").then(|| runtime.harness().clone());
    // Subscribed before the turn starts, so it carries every approval the
    // turn asks for.
    let approvals = super::harness::ApprovalFeed::subscribe(&runtime);
    let (req_id, sess_id) = (request_id.clone(), session_id.clone());

    runtime.spawn_tracked(async move {
        tracing::info!(request_id = %req_id, session_id = %sess_id, "starting turn execution");
        // Boxed: the turn's state machine is large, and moved by value into
        // the stream's futures it is copied across the worker's stack; a
        // debug build running a tool call then outgrows tokio's 2 MiB
        // worker stack.
        let turn = Box::pin(session.run_queued(prepared, input, stop, wake));
        drive_chat_sse(turn, subscriber, tx, &req_id, &sess_id, Some(transport_context), preview_owner, Some(approvals)).await;
    }).await;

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

/// Streams one chat turn: its own events, and the approvals that wait for
/// the owner in its session (`approvals`, the session being their root)
/// while it runs. The notices queued when the turn ends are sent before it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_chat_sse<F>(
    turn: F,
    mut subscriber: tokio::sync::broadcast::Receiver<AgentEvent>,
    tx: tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    request_id: &str,
    session_id: &str,
    context: Option<Arc<crate::runtime::context::ContextCoordinator>>,
    preview_owner: Option<Arc<crate::harness::AttemptCoordinator>>,
    mut approvals: Option<super::harness::ApprovalFeed>,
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
                // Approval notices go first: one queued when the turn ends
                // (its own approval, answered just before) still reaches the
                // client ahead of `done` or the error, after which it stops
                // reading.
                biased;
                event = next_approval(&mut approvals), if approvals.is_some() => {
                    match event {
                        Ok(event) if event.root_session_id() == session_id => {
                            forward_sse(&tx, &mut client_connected, approval_sse(event)).await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(request_id, session_id, "chat stream missed {n} approval notices");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => approvals = None,
                    }
                }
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

async fn next_approval(
    feed: &mut Option<super::harness::ApprovalFeed>,
) -> Result<super::harness::ApprovalEvent, tokio::sync::broadcast::error::RecvError> {
    match feed {
        Some(feed) => feed.recv().await,
        None => std::future::pending().await,
    }
}

fn approval_sse(event: super::harness::ApprovalEvent) -> Event {
    match event {
        super::harness::ApprovalEvent::Requested(view) => json_event("approval_requested", json!(view)),
        super::harness::ApprovalEvent::Resolved(resolution) => json_event("approval_resolved", json!(resolution)),
    }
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

/// An error the daemon shows a client that it did not word for one (a
/// failure inside the harness, say): paths and secrets redacted
/// (`sanitize_error_str`), at most one transport field long.
pub(super) fn public_error(text: &str) -> String {
    presentation::prefix(&sanitize_error_str(text), crate::daemon::protocol::MAX_TRANSPORT_FIELD_BYTES).to_owned()
}

fn error_event(message: impl Into<String>) -> Event {
    let message = message.into();
    Event::default().event("error").data(presentation::prefix(
        &message,
        crate::daemon::protocol::MAX_TRANSPORT_FIELD_BYTES,
    ))
}

/// A non-image attachment of a chat message as the text part the model is
/// given for it, `[Attached file: name (path)]`: the model opens the file by
/// its path. `sent_message` reads the part back.
struct AttachedFile<'a> {
    name: &'a str,
    path: &'a str,
}

impl<'a> AttachedFile<'a> {
    const OPENING: &'static str = "[Attached file: ";
    const CLOSING: &'static str = ")]";

    fn part(&self) -> ChatContentPart {
        ChatContentPart::text(format!("{}{} ({}{}", Self::OPENING, self.name, self.path, Self::CLOSING))
    }

    /// The file `text` names, when it is such a part. Both the name and the
    /// path may hold ` (` and `)`; the path is absolute
    /// (`resolve_chat_attachments` canonicalizes it) and a file name holds no
    /// `/`, so the name ends at the first ` (` an absolute path follows.
    fn read(text: &'a str) -> Option<Self> {
        let inner = text.strip_prefix(Self::OPENING)?.strip_suffix(Self::CLOSING)?;
        inner.match_indices(" (").find_map(|(at, separator)| {
            let path = &inner[at + separator.len()..];
            std::path::Path::new(path).is_absolute().then(|| AttachedFile { name: &inner[..at], path })
        })
    }

    fn attachment(&self) -> crate::runtime::conversation::AttachmentRef {
        crate::runtime::conversation::AttachmentRef {
            path: self.path.to_owned(),
            name: self.name.to_owned(),
            mime_type: crate::runtime::conversation::mime_type_for_path(std::path::Path::new(self.path)).0,
            size_bytes: None,
            is_image: false,
        }
    }
}

/// The attachment an image part of a chat message is: `resolve_chat_attachments`
/// gives it the file's path and its name as `alt`.
fn image_attachment(path: &str, alt: Option<&str>) -> crate::runtime::conversation::AttachmentRef {
    let file = std::path::Path::new(path);
    let name = alt.or_else(|| file.file_name().and_then(|name| name.to_str())).unwrap_or(path);
    crate::runtime::conversation::AttachmentRef {
        path: path.to_owned(),
        name: name.to_owned(),
        mime_type: crate::runtime::conversation::mime_type_for_path(file).0,
        size_bytes: None,
        is_image: true,
    }
}

/// What the owner sent in a chat message, read back from the parts
/// `chat_handler` enqueued it with: the text they typed, and its
/// attachments in the order they were sent (a client re-attaches them by
/// path; `/chat` reads each file's size again). The typed text leads
/// `canonical` when there is any, and the conversation then keeps only the
/// message's images; a message with no text keeps every attachment there
/// instead. `model` carries every attachment either way. Nothing keeps the
/// typed text apart, so a typed line shaped exactly like an attached file
/// reads as one.
pub(super) fn sent_message(
    canonical: &[ChatContentPart],
    model: &[ChatContentPart],
) -> (String, Vec<crate::runtime::conversation::AttachmentRef>) {
    let typed = canonical.iter().find_map(|part| match part {
        ChatContentPart::Text { text } if AttachedFile::read(text).is_none() => Some(text.clone()),
        _ => None,
    });
    let attachments = model
        .iter()
        .filter_map(|part| match part {
            ChatContentPart::Image { source: crate::llm::types::ImageSource::LocalPath { path }, alt } => {
                Some(image_attachment(path, alt.as_deref()))
            }
            ChatContentPart::Text { text } => AttachedFile::read(text).map(|file| file.attachment()),
            _ => None,
        })
        .collect();
    (typed.unwrap_or_default(), attachments)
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
            parts.push(AttachedFile { name: &name, path: &canonical_path }.part());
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
            .merge(super::memories::routes())
            .merge(super::purge::routes())
            .merge(super::desktop_layout::routes())
            .route("/health", get(health_handler))
            .route("/v1/bootstrap", get(bootstrap_handler))
            .route("/v1/setup/status", get(setup_status_handler))
            .route("/v1/setup", post(setup_handler))
            .route("/v1/setup/skip", post(setup_skip_handler))
            .route("/v1/settings", get(settings_get_handler).post(settings_update_handler))
            .route("/v1/events", get(event_stream_handler))
            .route("/v1/projects", post(create_project_handler))
            .route("/v1/projects/{project_id}", patch(update_project_handler).delete(delete_project_handler))
            .route("/v1/sessions/{session_id}", get(session_snapshot_handler).patch(update_session_handler))
            .route("/v1/sessions/{session_id}/topics", get(list_session_topics_handler))
            .route("/v1/sessions/{session_id}/topics/{topic_id}", patch(update_session_topic_handler))
            .route("/v1/sessions/{session_id}/runs/{run_id}/working-context", get(working_context_handler))
            .route("/v1/sessions/{session_id}/clear", post(session_clear_handler))
            .route("/v1/sessions/{session_id}/history", post(session_history_handler))
            .route("/v1/sessions/{session_id}/fork", post(fork_session_handler))
            .route("/v1/tools/execute", post(execute_tool_handler))
            .route("/v1/logs", get(recent_logs_handler))
            .route("/v1/catalog", get(catalog_handler))
            .route("/v1/catalog/refresh", post(catalog_refresh_handler))
            .route("/v1/catalog/diff", post(catalog_diff_handler))
            .route("/v1/catalog/reset", post(catalog_reset_handler))
            .route("/v1/workspace/files", get(workspace_files_handler))
            .route("/v1/models/chat-route", post(set_chat_route_handler))
            .route("/chat/new", post(chat_new_handler))
            .route("/chat/{session_id}/cancel", post(chat_cancel_handler))
            .route("/chat", post(chat_handler).layer(DefaultBodyLimit::max(MAX_CHAT_BODY_BYTES)))
            .route("/context/read", post(context_read_handler))
            .route("/graph/runs", get(graph_runs_handler))
            .route("/graph/runs/{run_id}", get(graph_run_detail_handler))
            .route("/graph/runs/{run_id}/cancel", post(graph_cancel_handler))
            .route("/graph/runs/{run_id}/suspend", post(graph_suspend_handler))
            .route("/graph/runs/{run_id}/resume", post(graph_resume_handler))
            .route("/graph/runs/{run_id}/approval", post(graph_approval_handler))
            .route("/graph/runs/{run_id}/effect", post(graph_effect_handler))
            .layer(DefaultBodyLimit::max(MAX_DEFAULT_JSON_BODY_BYTES))
            .layer(middleware::from_fn_with_state(AuthState { general_token: auth_token, memory_operator_capability, data_root }, auth_middleware))
            .with_state(runtime);

        let bound_port = listener.local_addr()?.port();
        tracing::info!("miumiu daemon listening on 127.0.0.1:{bound_port}");
        let task = tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move { let _ = shutdown.changed().await; })
                .await
                .map_err(anyhow::Error::from)
        });
        Ok(Self { port: bound_port, task })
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
        ControlStatus, DaemonBootstrap,
        ModelRouteRequest, ProviderSettingsPatch,
        SessionHistoryRequest, SessionHistoryResponse, SessionPageQuery,
        SessionSnapshot, SettingsSnapshot, SetupResponse, ToolExecuteRequest, ToolExecuteResponse,
        UpdateProjectRequest, UpdateSessionRequest, UpdateSettingsRequest, UpdateSettingsResponse,
        WorkingContextView, MAX_RUNTIME_EVENT_BYTES, MAX_SESSION_PAGE_BYTES,
    };
    use crate::daemon::testing::TestServer;
    use plugin_config::DesktopLanguage;
    use crate::runtime::conversation::{
        AttachmentRef, ConversationDisposition, ConversationItemContent, ConversationItemRecord,
        ConversationStatus, ConversationTurnRecord, NoticeLevel,
    };
    use crate::runtime::run::{RunContext, RunKind};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TransportTestBundle;
    impl crate::composition::Bundle for TransportTestBundle {
        fn name() -> &'static str { "transport-test" }
        fn default_profile() -> crate::features::FeatureProfile {
            let mut p = crate::features::minimal_profile();
            p.features.retain(|i| i.feature.as_str() == crate::features::WORKSPACE_READ);
            p
        }
        fn compiled_features() -> &'static [&'static str] { &[crate::features::WORKSPACE_READ] }
        fn compiled_providers() -> &'static [ProviderId] { &[ProviderId::Anthropic] }
    }

    async fn transport_test_runtime() -> (tempfile::TempDir, Arc<Runtime>) {
        let temp = tempfile::tempdir().unwrap();
        // The workspace contains the data root, which file tools must still refuse.
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().join("data").to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let orig = json!({ "provider": "anthropic", "model": "transport-original" });
        std::fs::write(
            &paths.config,
            json!({
                "workspaceRoot": temp.path(),
                "agents": crate::runtime::config::AgentProfilesConfig::from_profile(
                    <TransportTestBundle as crate::composition::Bundle>::default_profile()
                ),
                "llm": {
                    "providers": {
                        "anthropic": {
                            "apiKey": "stub", "baseUrl": "http://127.0.0.1:1",
                            "models": {
                                "transport-original": { "name": "Transport Original", "limit": { "context": 32768, "output": 1024 } },
                                "transport-supported": { "name": "Transport Supported", "limit": { "context": 32768, "output": 1024 }, "capabilities": { "tools": true, "reasoning": true, "attachment": false, "modalities": { "input": ["text"], "output": ["text"] } } }
                            }
                        },
                        "openai": {
                            "apiKey": "stub", "baseUrl": "http://127.0.0.1:1",
                            "models": { "transport-openai": { "name": "Transport OpenAI", "limit": { "context": 32768, "output": 1024 } } }
                        }
                    },
                    "routing": { "chat": &orig, "general": &orig }
                }
            })
            .to_string(),
        )
        .unwrap();
        let runtime = Arc::new(Runtime::start::<TransportTestBundle>(&paths).await.unwrap());
        (temp, runtime)
    }

    async fn default_bundle_runtime() -> (tempfile::TempDir, crate::memory::paths::RuntimePaths, Arc<Runtime>) {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let route = json!({ "provider": "openai", "model": "gpt-4o" });
        std::fs::write(
            &paths.config,
            json!({
                "llm": {
                    "providers": { "openai": { "apiKey": "stub", "baseUrl": "http://127.0.0.1:1" } },
                    "routing": { "chat": &route, "general": &route }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::default()
            })
            .to_string(),
        )
        .unwrap();
        let runtime = Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap());
        (temp, paths, runtime)
    }

    async fn cap_server(
        runtime: &Arc<Runtime>,
        fill: &str,
    ) -> (watch::Sender<bool>, ChatServer, String, reqwest::Client, DaemonClient) {
        let (tx, rx) = watch::channel(false);
        let cap = fill.repeat(64);
        let server = ChatServer::start(runtime.clone(), 0, None, cap.clone(), rx).await.unwrap();
        let client = DaemonClient::connected_for_test(server.port, cap.clone());
        (tx, server, cap, reqwest::Client::new(), client)
    }

    async fn create_session(client: &DaemonClient, project_id: Option<&str>, title: Option<&str>) -> String {
        let created: Value = client
            .post_json("/chat/new", &ChatNewRequest { project_id: project_id.map(str::to_string), title: title.map(str::to_string) })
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
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap();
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

    fn notice_item(item_id: String, sequence: u64, started_at_ts: u64, text: String) -> ConversationItemRecord {
        ConversationItemRecord {
            source: None,
            item_id,
            sequence,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts,
            completed_at_ts: Some(started_at_ts),
            content: ConversationItemContent::Notice { level: NoticeLevel::Info, text },
        }
    }

    async fn seed_completed_chat_turn(
        runtime: &Runtime,
        session_id: &str,
        prompt: &str,
        reply: &str,
        ts: u64,
    ) -> String {
        let run = RunContext::chat(session_id, runtime.feature_snapshot());
        let run_id = run.run_id.clone();
        let mut turn = ConversationTurnRecord::new(session_id, &run_id, RunKind::Chat, prompt);
        let _turn_ctx = runtime
            .context
            .clone()
            .begin_turn(run.clone(), vec![ChatContentPart::text(prompt)], turn.clone(), None)
            .await
            .unwrap();
        let msg_id = format!("{run_id}:step:0");
        runtime
            .context
            .append(&run, format!("{msg_id}:start"), mmdb::context::HistoryKind::AssistantStarted { message_id: msg_id.clone() }, json!({ "turn": 0 }))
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
                json!({ "message": miumiu_contracts::model::ModelMessage::assistant(reply), "tool_receipt_ids": Vec::<String>::new() }),
            )
            .await
            .unwrap();
        turn.status = ConversationStatus::Completed;
        turn.completed_at_ts = Some(ts);
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: format!("{run_id}:assistant"),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 99,
            completed_at_ts: Some(ts),
            content: ConversationItemContent::AssistantMessage { text: reply.to_string() },
        });
        let outcome = crate::runtime::context::turn_outcome(ConversationStatus::Completed, None, None, None).unwrap();
        runtime.context.close_turn(&run, outcome, Some(&turn)).await.unwrap();
        run_id
    }

    /// Records a non-chat turn that already ended as one standalone record presenting it.
    async fn present_ended(runtime: &Runtime, turn: &ConversationTurnRecord) {
        let mut run = RunContext::external(&turn.session_id, &turn.run_id, runtime.feature_snapshot()).with_topic(turn.topic_id);
        run.kind = turn.run_kind;
        let outcome = crate::runtime::context::turn_outcome(turn.status, turn.error.as_deref(), None, turn.elapsed_ms).unwrap();
        runtime.context.close_turn(&run, outcome, Some(turn)).await.unwrap();
    }

    /// The part a file attachment becomes reads back to the name and path it
    /// was built from, also when both hold parentheses and the name is not
    /// the file's; typed text that only looks like one does not read as one.
    #[test]
    fn an_attached_file_part_reads_back_to_its_name_and_path() {
        for (name, path) in [
            ("report (1).pdf", "/Users/me/Downloads/report (1).pdf"),
            ("Q3 figures", "/Users/me/old (2)/q3 (final).csv"),
            ("notes", "/tmp/notes"),
        ] {
            let part = AttachedFile { name, path }.part();
            let ChatContentPart::Text { text } = &part else { panic!("{part:?}") };
            let read = AttachedFile::read(text).unwrap();
            assert_eq!((read.name, read.path), (name, path));
        }
        for typed in ["[Attached file: notes]", "[Attached file: notes (relative/notes)]", "see report (1).pdf"] {
            assert!(AttachedFile::read(typed).is_none(), "{typed}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_message_identity_replays_receipt_and_conflicting_body_never_starts_another_run() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = TestServer::start(runtime.clone()).await;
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
        let ChatResponse::Existing(first) = server.client.submit_chat(&session, &submission).await.unwrap() else {
            panic!("duplicate must be JSON receipt");
        };
        assert_eq!(first.request.request_id, request_id);
        let wc_path = |s: &str| format!("/v1/sessions/{s}/runs/{}/working-context", first.request.run.run_id);
        let working: WorkingContextView = server.client.get_json::<Option<WorkingContextView>>(&wc_path(&session), &[]).await.unwrap()
            .expect("ordinary run has a working-context original");
        assert_eq!(working.run_id, first.request.run.run_id);
        assert!(working.revision >= 1 && working.source_count > 0);
        let encoded = serde_json::to_string(&working).unwrap();
        assert!(!encoded.contains(&submission.canonical_message) && !encoded.contains(&submission.model_message));
        assert!(server.client.get_json::<Option<WorkingContextView>>(&wc_path("other-session"), &[]).await.unwrap().is_none());
        runtime.store.claim_internal_session("reserved-work-intake", crate::runtime::store::InternalSessionPurpose::WorkIntake).unwrap();
        assert!(server.client.get_json::<Option<WorkingContextView>>(&wc_path("reserved-work-intake"), &[]).await.unwrap().is_none());

        let mut conflict = submission.clone();
        conflict.canonical_message.push('!');
        assert!(server.client.submit_chat(&session, &conflict).await.err().unwrap().to_string().contains("409"));
        let turns = runtime.context.conversation(&session).await.unwrap();
        assert_eq!(turns.iter().filter(|t| t.run_kind == RunKind::Chat).count(), 1);
        assert!(matches!(&turns[0].items[0].content, ConversationItemContent::UserMessage { text, .. } if text == &submission.canonical_message));
        let fresh = ChatSubmission::new(submission.canonical_message.clone(), submission.model_message.clone());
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
        let server = TestServer::start(runtime.clone()).await;
        assert!(runtime.llm_registry.provider(ProviderId::OpenAi).unwrap().is_authenticated());
        assert!(!runtime.router().has_provider(ProviderId::OpenAi) && runtime.router().has_provider(ProviderId::Anthropic));
        assert!(runtime.llm_registry.get_model(ProviderId::OpenAi, "transport-openai").is_some());

        let denied: anyhow::Result<Value> = server.client.post_json("/v1/models/chat-route", &ModelRouteRequest {
            provider: "openai".into(), model: "transport-openai".into(), reasoning_effort: None,
        }).await;
        assert!(denied.is_err());
        assert_eq!(runtime.llm_registry.route_for(TaskType::Chat).unwrap().model, "transport-original");

        let bootstrap = server.client.bootstrap().await.unwrap();
        assert!(bootstrap.providers.iter().any(|p| p.id == ProviderId::Anthropic));
        assert!(bootstrap.providers.iter().all(|p| p.id != ProviderId::OpenAi));
        assert!(bootstrap.models.iter().all(|m| m.info.provider != ProviderId::OpenAi));

        let catalog: Value = server.client.get_json("/v1/catalog", &[]).await.unwrap();
        let catalog_models = catalog["models"].as_array().unwrap();
        assert!(catalog_models.iter().all(|m| m["info"]["provider"] != "openai"));
        assert!(catalog_models.iter().any(|m| m["info"]["provider"] == "anthropic"));

        let accepted: Value = server.client.post_json("/v1/models/chat-route", &ModelRouteRequest {
            provider: "anthropic".into(), model: "transport-supported".into(),
            reasoning_effort: Some(crate::llm::types::ReasoningEffort::High),
        }).await.unwrap();
        assert_eq!(accepted["ok"], true);
        assert_eq!(accepted["route"]["reasoningEffort"], "high");
        assert_eq!(server.client.bootstrap().await.unwrap().chat_route.and_then(|r| r.reasoning_effort), Some(crate::llm::types::ReasoningEffort::High));
        assert_eq!(runtime.llm_registry.route_for(TaskType::Chat).unwrap().model, "transport-supported");
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_tool_and_text_sse_keep_completion_and_exact_original_pages() {
        use crate::tools::types::ToolEffectContract;
        let (temp, runtime) = transport_test_runtime().await;
        runtime.try_create_session("main").await.unwrap();
        let original = "原文\n".repeat(300_000);
        assert!(original.len() > 2 * 1024 * 1024);
        std::fs::write(temp.path().join("large.txt"), &original).unwrap();
        let original_server = TestServer::start(runtime.clone()).await;
        let read: ToolExecuteResponse = original_server
            .client
            .post_json("/v1/tools/execute", &ToolExecuteRequest {
                operation_id: "large-read".into(), session_id: "main".into(),
                tool: "read".into(), input: json!({ "path": "large.txt" }),
            })
            .await
            .unwrap();
        assert!(read.result.success && read.result.output["content"] == original && read.result.output["truncated"] == false);
        // The direct call was a turn of its own: its result closed it.
        match runtime.context.turn_state("main", "large-read").await.unwrap() {
            Some(mmdb::context::TurnState::Closed(summary)) => {
                assert_eq!((summary.kind, summary.outcome.status), (mmdb::context::TurnKind::Tool, mmdb::context::TurnStatus::Completed))
            }
            other => panic!("expected the tool turn to be closed, got {other:?}"),
        }
        let full_result = serde_json::to_string(&read.result).unwrap();
        // A retry replays the whole recorded result, however large.
        let replayed: ToolExecuteResponse = original_server
            .client
            .post_json("/v1/tools/execute", &ToolExecuteRequest {
                operation_id: "large-read".into(), session_id: "main".into(),
                tool: "read".into(), input: json!({ "path": "large.txt" }),
            })
            .await
            .unwrap();
        assert_eq!(serde_json::to_string(&replayed.result).unwrap(), full_result);

        let start = AgentEvent::ToolStart {
            tool_name: "read".into(), tool_call_id: "large-arguments".into(),
            arguments: json!({ "path": "large.txt", "note": "x".repeat(2 * 1024 * 1024) }),
            effect_contract: ToolEffectContract::read_only(),
        };
        let run = RunContext::external("main", "transport-sse", runtime.feature_snapshot());
        runtime
            .context
            .append_marked(&run, mmdb::context::TurnMark::Open { kind: mmdb::context::TurnKind::Tool }, "large-arguments:call".into(), mmdb::context::HistoryKind::ToolCall {
                call_id: "large-arguments".into(), tool_name: "read".into(), message_id: None,
            }, serde_json::to_value(&start).unwrap(), Vec::new())
            .await
            .unwrap();

        let large_delta = "界\n\n".repeat(300_000);
        let expected_text = format!("A\nB{large_delta}");
        let scripted = Arc::new(vec![
            start,
            AgentEvent::ToolEnd {
                tool_name: "read".into(), tool_call_id: "large-read".into(), result: full_result,
                success: read.result.success, outcome: read.result.outcome, error: read.result.error.clone(),
            },
            AgentEvent::TextDelta { delta: "A".into() },
            AgentEvent::TextDelta { delta: "\n".into() },
            AgentEvent::TextDelta { delta: "B".into() },
            AgentEvent::TextDelta { delta: large_delta },
            AgentEvent::Reasoning { delta: String::new() },
            AgentEvent::Done { stop_reason: crate::llm::types::StopReason::Stop, usage: Default::default() },
        ]);
        let context = runtime.context.clone();
        let router = Router::new().route("/chat", post(move || {
            let (events, context) = (scripted.clone(), context.clone());
            async move {
                let (sender, receiver) = tokio::sync::broadcast::channel(16);
                let (tx, rx) = tokio::sync::mpsc::channel(4);
                let turn = async move {
                    for event in events.iter() { sender.send(event.clone()).unwrap(); }
                    Ok(())
                };
                tokio::spawn(drive_chat_sse(turn, receiver, tx, "bounded-test", "main", Some(context), None, None));
                let mut resp = Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx)).into_response();
                resp.headers_mut().insert(DAEMON_REQUEST_ID_HEADER, HeaderValue::from_static("bounded-test"));
                resp
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = DaemonClient::connected_for_test(port, "test-cap-000000000000000000000000".into());
        let events = match client.submit_chat("main", &ChatSubmission::new("hi".into(), "hi".into())).await.unwrap() {
            ChatResponse::Stream { mut events, .. } => drain_events(&mut events).await,
            _ => panic!("expected sse stream"),
        };
        handle.abort();

        let (mut reassembled, mut saw_done, mut saw_tool_end) = (String::new(), false, false);
        for ev in &events {
            match ev {
                AgentEvent::TextDelta { delta } => reassembled.push_str(delta),
                AgentEvent::Done { .. } => saw_done = true,
                AgentEvent::ToolEnd { tool_call_id, success, .. } if tool_call_id == "large-read" => saw_tool_end = *success,
                _ => {}
            }
        }
        assert!(saw_done && saw_tool_end && reassembled == expected_text);

        drop(original_server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_history_pages_preserve_all_turns_items_and_stale_cursor_detection() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = TestServer::start(runtime.clone()).await;
        let mut expected = Vec::new();
        for index in 0..70 {
            let mut turn = ConversationTurnRecord::new(
                "default", format!("page-turn-{index}"), RunKind::Task, format!("turn-{index}:{}", "z".repeat(256 * 1024)),
            );
            turn.status = ConversationStatus::Completed;
            present_ended(&runtime, &turn).await;
            expected.push(turn);
        }
        let mut wide = ConversationTurnRecord::new("default", "many-items", RunKind::Task, "wide");
        wide.status = ConversationStatus::Completed;
        for index in 1..140 {
            wide.items.push(notice_item(format!("wide:{index}"), index, wide.started_at_ts, format!("row {index}")));
        }
        present_ended(&runtime, &wide).await;
        expected.push(wide);
        assert!(serde_json::to_vec(&expected).unwrap().len() > 16 * 1024 * 1024);

        let first: SessionSnapshot = server.client.get_json("/v1/sessions/default", &[]).await.unwrap();
        assert!(serde_json::to_vec(&first).unwrap().len() <= MAX_SESSION_PAGE_BYTES && first.next_cursor.is_some());

        let (mut cursor, mut pages) = (first.next_cursor.clone(), 1);
        let mut all_ids: Vec<String> = first.conversations.iter().map(|t| t.run_id.clone()).collect();
        while let Some(next) = cursor {
            let page: SessionSnapshot = server.client.get_json("/v1/sessions/default", &[("cursor", next)]).await.unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_SESSION_PAGE_BYTES);
            all_ids.extend(page.conversations.iter().map(|t| t.run_id.clone()));
            cursor = page.next_cursor;
            pages += 1;
        }
        assert!(pages > 1);
        assert_eq!(server.client.session("default").await.unwrap().conversations.len(), expected.len());
        all_ids.dedup();
        assert_eq!(all_ids.len(), expected.len());

        let mut extra = ConversationTurnRecord::new("default", "late-turn", RunKind::Task, "new");
        extra.status = ConversationStatus::Completed;
        present_ended(&runtime, &extra).await;
        let stale = session_snapshot_handler(State(runtime.clone()), Path("default".into()), Query(SessionPageQuery { cursor: first.next_cursor })).await;
        assert!(matches!(stale, Err(ApiError(StatusCode::CONFLICT, _))));
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn runtime_sse_bounds_cumulative_items_and_requests_paged_resync() {
        use crate::runtime::conversation::ConversationEvent;
        let big = "界".repeat(800_000);
        let turn = ConversationTurnRecord::new("default", "big-run", RunKind::Chat, "input");
        let mut item = turn.items[0].clone();
        item.item_id = "big-run:assistant".into();
        item.sequence = 1;
        item.revision = 23;
        item.status = ConversationStatus::Completed;
        item.content = ConversationItemContent::AssistantMessage { text: big.clone() };

        let mut wide_turn = ConversationTurnRecord::new("default", "wide-run", RunKind::Chat, "wide");
        for idx in 1..400 {
            wide_turn.items.push(notice_item(format!("wide-run:{idx}"), idx, wide_turn.started_at_ts, "entry ".repeat(200)));
        }

        let ev_item = presentation::runtime_event(1, DaemonEventPayload::Conversation(ConversationEvent::ItemCompleted {
            session_id: "default".into(), run_id: turn.run_id.clone(), item: item.clone(),
        }));
        assert!(serde_json::to_vec(&ev_item).unwrap().len() <= MAX_RUNTIME_EVENT_BYTES);
        assert!(matches!(ev_item.payload, DaemonEventPayload::Conversation(ConversationEvent::ItemCompleted { .. })));

        for payload in [
            DaemonEventPayload::Conversation(ConversationEvent::ItemDelta {
                session_id: "default".into(), run_id: turn.run_id.clone(), item_id: item.item_id.clone(), revision: 24, delta: big,
            }),
            DaemonEventPayload::Conversation(ConversationEvent::TurnStarted {
                session_id: "default".into(), run_id: wide_turn.run_id.clone(), turn: wide_turn,
            }),
        ] {
            let ev = presentation::runtime_event(2, payload);
            assert!(serde_json::to_vec(&ev).unwrap().len() <= MAX_RUNTIME_EVENT_BYTES);
            assert!(matches!(ev.payload, DaemonEventPayload::ResyncRequired));
        }
    }

    #[tokio::test]
    async fn dropped_sse_receiver_does_not_cancel_and_full_queue_backpressures() {
        let (events, subscriber) = tokio::sync::broadcast::channel(8);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        let completed = Arc::new(AtomicBool::new(false));
        let (completed_clone, events_clone) = (completed.clone(), events.clone());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(drive_chat_sse(
            async move {
                let _ = started_tx.send(());
                let _ = finish_rx.await;
                let _ = events_clone.send(AgentEvent::TextDelta { delta: "after drop".into() });
                let _ = events_clone.send(AgentEvent::Done { stop_reason: crate::llm::types::StopReason::Stop, usage: Default::default() });
                completed_clone.store(true, Ordering::SeqCst);
                Ok(())
            },
            subscriber, tx, "req-drop", "default", None, None, None,
        ));
        started_rx.await.unwrap();
        let _ = finish_tx.send(());
        driver.await.unwrap();
        assert!(completed.load(Ordering::SeqCst));

        let (events2, subscriber2) = tokio::sync::broadcast::channel(8);
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(1);
        let driver2 = tokio::spawn(drive_chat_sse(
            async move {
                for ch in ["a", "b", "c"] { let _ = events2.send(AgentEvent::TextDelta { delta: ch.into() }); }
                let _ = events2.send(AgentEvent::Done { stop_reason: crate::llm::types::StopReason::Stop, usage: Default::default() });
                Ok(())
            },
            subscriber2, tx2, "req-bp", "default", None, None, None,
        ));
        let mut received = Vec::new();
        while let Some(item) = rx2.recv().await {
            received.push(item.unwrap());
        }
        driver2.await.unwrap();
        assert_eq!(received.len(), 4);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workspace_file_search_finds_matches_beyond_the_listing_cap() {
        let (temp, runtime) = transport_test_runtime().await;
        let bulk = temp.path().join("aaa");
        std::fs::create_dir_all(&bulk).unwrap();
        for i in 0..5_100 {
            std::fs::write(bulk.join(format!("f{i:05}.txt")), b"").unwrap();
        }
        std::fs::create_dir_all(temp.path().join("zzz")).unwrap();
        std::fs::write(temp.path().join("zzz/needle.rs"), b"").unwrap();
        let query = |q: Option<&str>| crate::daemon::protocol::WorkspaceFilesQuery { query: q.map(str::to_owned), ..Default::default() };
        let found: WorkspaceFiles = resp_json(workspace_files_handler(State(runtime.clone()), Query(query(Some("needle")))).await.unwrap().into_response()).await;
        assert_eq!(found.files, vec!["zzz/needle.rs".to_string()]);
        let all: WorkspaceFiles = resp_json(workspace_files_handler(State(runtime.clone()), Query(query(None))).await.unwrap().into_response()).await;
        assert_eq!(all.files.len(), 5_000);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn chat_cancel_handler_accepts_an_existing_session() {
        let (_temp, runtime) = transport_test_runtime().await;
        runtime.try_create_session("main").await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(DAEMON_REQUEST_ID_HEADER, HeaderValue::from_static("req-1"));
        let resp = chat_cancel_handler(State(runtime.clone()), Path("main".into()), headers.clone()).await.unwrap().into_response();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let missing = chat_cancel_handler(State(runtime), Path("does-not-exist".into()), headers).await;
        assert!(matches!(missing, Err(ApiError(StatusCode::NOT_FOUND, _))));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bootstrap_and_session_snapshots_expose_daemon_owned_runtime() {
        let (_temp, paths, runtime) = default_bundle_runtime().await;
        let boot_resp = bootstrap_handler(State(runtime.clone())).await.unwrap();
        assert_eq!(boot_resp.status(), StatusCode::OK);
        assert_eq!(boot_resp.headers()[DAEMON_API_VERSION_HEADER].to_str().unwrap(), DAEMON_API_VERSION.to_string());
        let bootstrap: DaemonBootstrap = resp_json(boot_resp).await;
        assert!(bootstrap.data_root == paths.root && bootstrap.default_session_id.starts_with("chat-") && !bootstrap.tools.is_empty());
        assert!(bootstrap.sessions.iter().any(|s| s.session_id == bootstrap.default_session_id));

        // Reading an unknown session is a 404; it no longer creates the session.
        assert!(matches!(session_snapshot_handler(State(runtime.clone()), Path("remote-ui".into()), Query(SessionPageQuery::default())).await, Err(ApiError(StatusCode::NOT_FOUND, _))));
        runtime.store.create_session_metadata("remote-ui", "chat", None, None).await.unwrap();
        let snap_resp = session_snapshot_handler(State(runtime.clone()), Path("remote-ui".into()), Query(SessionPageQuery::default())).await.unwrap().into_response();
        assert_eq!(snap_resp.status(), StatusCode::OK);
        let snapshot: SessionSnapshot = resp_json(snap_resp).await;
        assert!(snapshot.session_id == "remote-ui" && !snapshot.tools.is_empty());

        // An evicted (or not yet reloaded after restart) session opens again for chat;
        // an unknown id stays unknown.
        assert!(runtime.drop_session("remote-ui").await);
        assert!(runtime.get_session("remote-ui").await.is_none());
        assert!(runtime.open_session("remote-ui").await.unwrap().is_some());
        assert!(runtime.open_session("never-created").await.unwrap().is_none());
        assert!(runtime.store.get_chat_session_summary("never-created").await.unwrap().is_none());

        let remote = runtime.get_session("remote-ui").await.unwrap();
        let _guard = remote.try_lock_history().unwrap();
        assert!(matches!(session_clear_handler(State(runtime.clone()), Path("remote-ui".into())).await, Err(ApiError(StatusCode::CONFLICT, _))));
        drop(_guard);

        // No workspaceRoot is configured, so tools run in the default workspace.
        runtime.try_create_session("main").await.unwrap();
        std::fs::write(runtime.workspace_root().join("Cargo.toml"), "[package]\n").unwrap();
        let tool_req = ToolExecuteRequest {
            operation_id: "direct-read-1".into(), session_id: "main".into(),
            tool: "read".into(), input: json!({ "path": "Cargo.toml" }),
        };
        let first = execute_tool_handler(State(runtime.clone()), Json(tool_req.clone())).await.unwrap().0;
        let again = execute_tool_handler(State(runtime.clone()), Json(tool_req)).await.unwrap().0;
        assert!(first.result.success);
        assert_eq!(serde_json::to_value(&again).unwrap(), serde_json::to_value(&first).unwrap());

        let conc = ToolExecuteRequest {
            operation_id: "direct-read-2".into(), session_id: "main".into(),
            tool: "read".into(), input: json!({ "path": "Cargo.toml" }),
        };
        let (r1, r2) = tokio::join!(
            execute_tool_handler(State(runtime.clone()), Json(conc.clone())),
            execute_tool_handler(State(runtime.clone()), Json(conc)),
        );
        assert_eq!(serde_json::to_value(r1.unwrap().0).unwrap(), serde_json::to_value(r2.unwrap().0).unwrap());
        // Each operation recorded one call, in a turn of its own.
        for op in ["direct-read-1", "direct-read-2"] {
            let calls = runtime.context
                .call(runtime.context.access(None, mmdb::Actor::System), move |s| s.turn_calls("main", op, None, 10))
                .await.unwrap();
            assert!(matches!(calls.calls.as_slice(), [call] if call.call_id == op && call.result.is_some()));
        }

        let (orig_call, orig_res) = runtime.context
            .call(runtime.context.access(None, mmdb::Actor::System), |s| s.tool_history("main", "direct-read-1"))
            .await.unwrap();
        let call_ev: AgentEvent = serde_json::from_value(runtime.context.read_json(&orig_call.unwrap()).await.unwrap()).unwrap();
        assert!(matches!(call_ev, AgentEvent::ToolStart { tool_call_id, .. } if tool_call_id == "direct-read-1"));
        let res_ev: AgentEvent = serde_json::from_value(runtime.context.read_json(&orig_res.unwrap()).await.unwrap()).unwrap();
        assert!(matches!(res_ev, AgentEvent::ToolEnd { success: true, .. }));

        if runtime.feature_snapshot().contains_feature_id(crate::features::PROCESS_SHELL) {
            // In the default workspace: the rest of the data root is out of a shell's reach.
            let effect_file = runtime.workspace_root().join("command-effects.txt");
            let command = format!("printf x >> '{}'", effect_file.display());
            let direct = ToolExecuteRequest {
                operation_id: "direct-effect-once".into(), session_id: "main".into(),
                tool: "shell".into(), input: json!({ "command": command }),
            };
            let ran = execute_tool_handler(State(runtime.clone()), Json(direct.clone())).await.unwrap().0;
            assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "x");
            // Clearing the session hides its history from view but keeps it:
            // the retry replays the recorded result and runs nothing.
            assert!(session_clear_handler(State(runtime.clone()), Path("main".into())).await.is_ok());
            let replayed = execute_tool_handler(State(runtime.clone()), Json(direct)).await.unwrap().0;
            assert_eq!(serde_json::to_value(&replayed).unwrap(), serde_json::to_value(&ran).unwrap());
            assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "x");
        } else {
            let disabled = execute_tool_handler(State(runtime.clone()), Json(ToolExecuteRequest {
                operation_id: "disabled-shell".into(), session_id: "main".into(),
                tool: "shell".into(), input: json!({ "command": "exit 0" }),
            })).await.unwrap().into_response();
            let res: ToolExecuteResponse = resp_json(disabled).await;
            assert!(!res.result.success && res.result.outcome == crate::tools::types::ToolOutcome::RejectedBeforeDispatch);
            assert!(runtime.context.turn_state("main", "disabled-shell").await.unwrap().is_none());
        }
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A session holds one open turn at a time, and a direct tool call is a
    /// turn of its own: while another turn is open in the session the call is
    /// refused (409) before its call is recorded, so the tool does not run,
    /// and the same operation runs once that turn has ended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_direct_tool_call_is_refused_while_another_turn_is_open() {
        let (_temp, _paths, runtime) = default_bundle_runtime().await;
        runtime.try_create_session("main").await.unwrap();
        std::fs::write(runtime.workspace_root().join("notes.txt"), "kept\n").unwrap();
        let request = || ToolExecuteRequest {
            operation_id: "while-busy".into(), session_id: "main".into(), tool: "read".into(), input: json!({ "path": "notes.txt" }),
        };
        let execute = || execute_tool_handler(State(runtime.clone()), Json(request()));
        let held = crate::daemon::testing::human_turn(
            &runtime.context, "main", "a turn that is still open", runtime.feature_snapshot(), crate::features::FeatureScopeId::GLOBAL,
        )
        .await;

        let Err(ApiError(status, body)) = execute().await else { panic!("a busy session refuses the call") };
        assert_eq!(status, StatusCode::CONFLICT);
        let reason = body["error"].as_str().unwrap();
        assert!(reason.contains("open turn") && reason.contains(&held.turn.run.run_id), "{reason}");
        assert!(runtime.context.turn_state("main", "while-busy").await.unwrap().is_none(), "nothing was recorded or run");

        held.end().await;
        let ran = execute().await.unwrap().0;
        assert!(ran.result.success && ran.result.output["content"].as_str().unwrap().contains("kept"));
        match runtime.context.turn_state("main", "while-busy").await.unwrap() {
            Some(mmdb::context::TurnState::Closed(summary)) => assert_eq!(summary.outcome.status, mmdb::context::TurnStatus::Completed),
            other => panic!("expected the operation's turn to be closed, got {other:?}"),
        }
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A message waits in its session's queue while a direct tool call's turn
    /// is open there, and starts once that turn closes outside the call: the
    /// call's request was dropped mid-tool (its turn closes itself as
    /// interrupted), or its result could not be written and a retry of the
    /// operation closes the turn left open. Neither close takes the session's
    /// queue, so each tells the session it happened. Meanwhile the session's
    /// view says the message waits for an open turn of the session, not for
    /// a turn slot: slots are free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_waiting_behind_a_direct_tool_turn_starts_once_it_closes() {
        use crate::harness::inbox::{self, Delivery};
        use crate::tools::types::{ToolEffectContract, ToolOutcome};
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::daemon::testing::standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        // Operation ids are daemon-wide: each session's call has its own.
        let request = |session: &str| ToolExecuteRequest {
            operation_id: format!("{session}-op"), session_id: session.into(), tool: "read".into(), input: json!({ "path": "notes.txt" }),
        };
        for (session, dropped) in [("dropped", true), ("retried", false)] {
            runtime.try_create_session(session).await.unwrap();
            let operation = request(session).operation_id;
            claim_operation(&runtime, "daemon.tool_operations", &operation, &request(session)).unwrap();
            let run = RunContext::external(session, &operation, runtime.feature_snapshot());
            let turn = runtime.context
                .begin_direct_tool(&run, "read", &request(session).input, ToolEffectContract::read_only())
                .await
                .unwrap();
            let submission = ChatSubmission { message_id: format!("{session}-next"), ..ChatSubmission::new("and now?".into(), "and now?".into()) };
            let admitted = server.client.admit_chat(session, &submission).await.unwrap();
            let message_run = admitted["request"]["run"]["runId"].as_str().unwrap().to_owned();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let pending = inbox::receipt(&runtime.store.shared_state(), session, &submission.message_id).unwrap().unwrap();
            assert_eq!(pending.delivery, Delivery::Pending, "the message waits behind the tool's turn");
            let view = crate::daemon::harness::current_session(&runtime, session).unwrap();
            let waits: Vec<_> = view.queued.into_iter().map(|q| q.waits_for).collect();
            assert_eq!(waits, [crate::daemon::harness::WaitsFor::OpenTurn], "the view names an open turn while turn slots are free");

            if dropped {
                drop(turn);
            } else {
                turn.abandon();
                let unknown = execute_tool_handler(State(runtime.clone()), Json(request(session))).await.unwrap().0;
                assert_eq!(unknown.result.outcome, ToolOutcome::EffectUnknown);
            }
            let runs = crate::runtime::run::RunEngine::new(runtime.store.clone());
            let started = tokio::time::timeout(Duration::from_secs(10), async {
                while runs.get_run(&message_run).unwrap().is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            assert!(started.await.is_ok(), "the message in '{session}' did not start once the tool's turn closed");
            match runtime.context.turn_state(session, &operation).await.unwrap() {
                Some(mmdb::context::TurnState::Closed(summary)) => assert_eq!(summary.outcome.status, mmdb::context::TurnStatus::Interrupted),
                other => panic!("expected the tool's turn to be closed, got {other:?}"),
            }
        }
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// Messages that wait in a held session's queue take none of the turns
    /// the daemon runs at once: with more of them waiting than turns may run,
    /// a message to another session is still admitted and starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn messages_waiting_behind_a_held_turn_leave_other_sessions_their_turns() {
        use crate::tools::types::ToolEffectContract;
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::daemon::testing::standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        runtime.try_create_session("held").await.unwrap();
        runtime.try_create_session("free").await.unwrap();
        let held = RunContext::external("held", "held-op", runtime.feature_snapshot());
        let turn = runtime.context.begin_direct_tool(&held, "read", &json!({}), ToolEffectContract::read_only()).await.unwrap();
        let submit = |session: &'static str, message: String| {
            let client = server.client.clone();
            async move {
                let submission = ChatSubmission { message_id: message, ..ChatSubmission::new("and now?".into(), "and now?".into()) };
                client.admit_chat(session, &submission).await
            }
        };
        for n in 0..=runtime.session_runtime.turn_slots.available_permits() {
            submit("held", format!("held-{n}")).await.unwrap();
        }
        let admitted = submit("free", "free-1".into()).await.expect("another session's message is admitted");
        let run = admitted["request"]["run"]["runId"].as_str().unwrap().to_owned();
        let runs = crate::runtime::run::RunEngine::new(runtime.store.clone());
        let started = tokio::time::timeout(Duration::from_secs(10), async {
            while runs.get_run(&run).unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert!(started.await.is_ok(), "another session's message starts while the held session's messages wait");
        assert_eq!(runtime.context.open_runs("held").await.unwrap(), ["held-op"], "the held session's messages still wait");
        turn.abandon();
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retried_direct_tool_operation_returns_what_history_recorded() {
        use crate::tools::types::{ToolEffectContract, ToolOutcome};
        let (_temp, _paths, runtime) = default_bundle_runtime().await;
        runtime.try_create_session("main").await.unwrap();
        std::fs::write(runtime.workspace_root().join("notes.txt"), "kept\n").unwrap();
        let request = |op: &str| ToolExecuteRequest {
            operation_id: op.into(), session_id: "main".into(), tool: "read".into(), input: json!({ "path": "notes.txt" }),
        };
        let execute = |request: ToolExecuteRequest| {
            let runtime = runtime.clone();
            async move { execute_tool_handler(State(runtime), Json(request)).await.map(|response| response.0) }
        };
        // A process that dies after recording the call, before the result.
        let cut_off = |op: &'static str| {
            let runtime = runtime.clone();
            async move {
                claim_operation(&runtime, "daemon.tool_operations", op, &request(op)).unwrap();
                let run = RunContext::external("main", op, runtime.feature_snapshot());
                runtime.context
                    .begin_direct_tool(&run, "read", &request(op).input, ToolEffectContract::read_only())
                    .await
                    .unwrap()
                    .abandon();
            }
        };
        let calls = |op: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime.context
                    .call(runtime.context.access(None, mmdb::Actor::System), move |s| s.turn_calls("main", op, None, 10))
                    .await
                    .unwrap()
                    .calls
            }
        };

        // Stopped after claiming the operation, before its call was recorded: the
        // tool never ran, so the retry runs it.
        claim_operation(&runtime, "daemon.tool_operations", "claimed-only", &request("claimed-only")).unwrap();
        let ran = execute(request("claimed-only")).await.unwrap();
        assert!(ran.result.success && ran.result.output["content"].as_str().unwrap().contains("kept"));
        assert_eq!(calls("claimed-only").await.len(), 1);

        // Stopped after the call was recorded: the tool may have run. The restart
        // ends the turn, and every retry returns the unknown outcome it recorded.
        cut_off("restarted").await;
        runtime.context.recover_interrupted(runtime.harness().ledger()).await.unwrap();
        let unknown = execute(request("restarted")).await.unwrap();
        assert!(!unknown.result.success && unknown.result.outcome == ToolOutcome::EffectUnknown && unknown.result.output.is_null());
        assert!(unknown.result.error.as_deref().unwrap().contains("reconcile the existing effect"));
        assert_eq!(serde_json::to_value(execute(request("restarted")).await.unwrap()).unwrap(), serde_json::to_value(&unknown).unwrap());
        assert!(matches!(calls("restarted").await.as_slice(), [call] if call.result.is_some()));

        // Without a restart (its result could not be written), the retry ends the
        // turn the operation left open in the same way.
        cut_off("unwritten").await;
        let unknown = execute(request("unwritten")).await.unwrap();
        assert!(!unknown.result.success && unknown.result.outcome == ToolOutcome::EffectUnknown);
        match runtime.context.turn_state("main", "unwritten").await.unwrap() {
            Some(mmdb::context::TurnState::Closed(summary)) => {
                assert_eq!((summary.kind, summary.outcome.status), (mmdb::context::TurnKind::Tool, mmdb::context::TurnStatus::Interrupted))
            }
            other => panic!("expected the operation's turn to be closed, got {other:?}"),
        }

        // Another request under a used id, or an id that names another run of the
        // session, is refused.
        let mut other = request("claimed-only");
        other.input = json!({ "path": "elsewhere.txt" });
        assert!(matches!(execute(other).await, Err(ApiError(StatusCode::CONFLICT, _))));
        let chat = seed_completed_chat_turn(&runtime, "main", "hello", "hi", 1).await;
        assert!(matches!(execute(request(&chat)).await, Err(ApiError(StatusCode::CONFLICT, _))));

        // A graph node's execution is a tool's turn too, under its graph run: an
        // id that names one is refused whether the node runs or has ended, and
        // the node's turn is left as it was.
        let node_id = "graph-run:1:read:1";
        let mut node = RunContext::external("main", node_id, runtime.feature_snapshot());
        node.parent_run_id = Some("graph-run".into());
        runtime.context.begin_node_turn(&node, "read", &json!({}), ToolEffectContract::read_only()).await.unwrap();
        assert!(matches!(execute(request(node_id)).await, Err(ApiError(StatusCode::CONFLICT, _))));
        assert!(matches!(runtime.context.turn_state("main", node_id).await.unwrap(), Some(mmdb::context::TurnState::Open(_))));
        let read = crate::tools::types::ToolResult {
            context_sources: Vec::new(), success: true, output: json!({}), outcome: ToolOutcome::Succeeded, error: None,
        };
        runtime.context.end_node_turn(&node, "read", &read).await.unwrap();
        assert!(matches!(execute(request(node_id)).await, Err(ApiError(StatusCode::CONFLICT, _))));
        match runtime.context.turn_state("main", node_id).await.unwrap() {
            Some(mmdb::context::TurnState::Closed(summary)) => assert_eq!(summary.outcome.status, mmdb::context::TurnStatus::Completed),
            other => panic!("expected the node's turn to be closed, got {other:?}"),
        }
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn privileged_http_requires_capability_before_limits_and_ignores_forwarded_ip() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_temp, _paths, runtime) = default_bundle_runtime().await;
        let (_shutdown_tx, server, capability, client, test_client) = cap_server(&runtime, "a").await;
        let bootstrap_url = format!("http://127.0.0.1:{}/v1/bootstrap", server.port);
        assert_eq!(client.get(&bootstrap_url).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(client.get(&bootstrap_url).header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability).send().await.unwrap().status(), StatusCode::UPGRADE_REQUIRED);
        assert_eq!(req_with_cap(&client, server.port, &capability, reqwest::Method::GET, "/v1/bootstrap", None).await.status(), StatusCode::OK);

        for route in ["/context/read", "/graph/runs/unknown/cancel"] {
            assert_eq!(client.post(format!("http://127.0.0.1:{}{route}", server.port)).json(&json!({})).send().await.unwrap().status(), StatusCode::UNAUTHORIZED, "{route}");
        }

        let context_run = RunContext::chat("http-history", runtime.feature_snapshot());
        let payload = json!({ "text": "完整原文".repeat(6000) });
        let original = runtime.context.append_once(&context_run, "http-original".into(), mmdb::context::HistoryKind::Notice, payload.clone()).await.unwrap();
        let expected = serde_json::to_vec(&payload).unwrap();
        let (mut bytes, mut offset) = (Vec::new(), 0);
        loop {
            let page: crate::runtime::context::ContextSourcePage = test_client
                .post_json("/context/read", &crate::runtime::context::ContextReadRequest::Source {
                    session: "http-history".into(), sequence: original.history_sequence.unwrap(), offset, limit: 8192,
                })
                .await
                .unwrap();
            assert_eq!(page.pin, original.pin);
            bytes.extend(page.page.bytes);
            match page.page.next_offset { Some(next) => offset = next, None => break }
        }
        assert_eq!(bytes, expected);


        let mut unauth = tokio::net::TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
        unauth.write_all(format!(
            "POST /v1/memories HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_DEFAULT_JSON_BODY_BYTES + 1
        ).as_bytes()).await.unwrap();
        let mut buf = [0_u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), unauth.read(&mut buf)).await.expect("auth waited for body").unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 401"));

        let memories_url = format!("http://127.0.0.1:{}/v1/memories", server.port);
        assert_eq!(client.get(&memories_url).header(MEMORY_OPERATOR_CAPABILITY_HEADER, "wrong-capability").send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(client.get(&memories_url).header("x-forwarded-for", "127.0.0.1").send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

        let accepted = req_with_cap(&client, server.port, &capability, reqwest::Method::GET, "/v1/memories", None).await;
        let expected = if runtime.feature_snapshot().contains_feature_id(crate::features::KNOWLEDGE_MEMORY) {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        assert_eq!(accepted.status(), expected);
        // The evidence-memory operator routes are gone.
        for (method, route) in [(reqwest::Method::POST, "/memory/operator"), (reqwest::Method::GET, "/memory/evidence/01ARZ3NDEKTSV4RRFFQ69G5FAV/source")] {
            let gone = req_with_cap(&client, server.port, &capability, method, route, Some(json!({}))).await;
            assert_eq!(gone.status(), StatusCode::NOT_FOUND, "{route}");
        }
        server.abort_for_test();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn server_shutdown_timeout_aborts_retained_task() {
        struct AbortMarker(Arc<AtomicBool>);
        impl Drop for AbortMarker {
            fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
        }
        let aborted = Arc::new(AtomicBool::new(false));
        let marker = AbortMarker(aborted.clone());
        let server = ChatServer {
            port: 0,
            task: tokio::spawn(async move { let _marker = marker; std::future::pending::<()>().await; Ok(()) }),
        };
        assert!(server.wait_for_shutdown(Duration::from_millis(1)).await.unwrap_err().to_string().contains("was aborted"));
        assert!(aborted.load(Ordering::SeqCst));
    }

    #[test]
    fn graph_redaction_validation_and_error_mapping() {
        let mut dirty = json!({ "apiKey": "sk-secret", "nested": { "authorization": "Bearer tok", "keep": 1 } });
        redact_public_json(&mut dirty, sanitize_error_str, redact_secret_tokens);
        assert_eq!(dirty["apiKey"], "[REDACTED]");
        assert_eq!(dirty["nested"]["authorization"], "[REDACTED]");
        assert_eq!(dirty["nested"]["keep"], 1);
        let redacted = sanitize_error_str("Bearer top-secret-token /private/path");
        assert!(redacted.contains("<redacted>") && redacted.contains("<path>") && !redacted.contains("top-secret-token") && !redacted.contains("/private/path"));

        assert_eq!(graph_error_status("unknown run_id"), StatusCode::NOT_FOUND);
        assert_eq!(graph_error_status("revision conflict"), StatusCode::CONFLICT);
        assert_eq!(graph_error_status("planner returned invalid json"), StatusCode::BAD_GATEWAY);
        assert_eq!(graph_error_status("graph engine not configured"), StatusCode::SERVICE_UNAVAILABLE);

        assert!(serde_json::from_value::<EffectResolutionRequest>(json!({ "committed": true })).unwrap().output.is_none());
        assert_eq!(serde_json::from_value::<EffectResolutionRequest>(json!({ "committed": true, "output": null })).unwrap().output, Some(None));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_routes_session_metadata_and_workspace_scoping() {
        let (_temp, runtime) = transport_test_runtime().await;
        let (_tx, server, cap, http, client) = cap_server(&runtime, "p").await;

        let p_resp = req_with_cap(&http, server.port, &cap, reqwest::Method::POST, "/v1/projects", Some(json!({ "name": "Alpha", "instructions": "Be careful." }))).await;
        assert_eq!(p_resp.status(), StatusCode::CREATED);
        let project: crate::runtime::store::ProjectRecord = p_resp.json().await.unwrap();
        assert_eq!(project.name, "Alpha");

        let sid = create_session(&client, Some(&project.id), Some("Session A")).await;
        let renamed = req_with_cap(&http, server.port, &cap, reqwest::Method::PATCH, &format!("/v1/sessions/{sid}"), Some(
            serde_json::to_value(UpdateSessionRequest { title: Some(Some("Renamed".into())), project_id: None }).unwrap(),
        )).await;
        assert_eq!(renamed.status(), StatusCode::OK);
        assert_eq!(renamed.json::<crate::runtime::store::ChatSessionSummary>().await.unwrap().title, "Renamed");
        // A session is never deleted, only purged (`/v1/sessions/{id}/purge`).
        let deleted = req_with_cap(&http, server.port, &cap, reqwest::Method::DELETE, &format!("/v1/sessions/{sid}"), None).await;
        assert_eq!(deleted.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(runtime.store.get_chat_session_summary(&sid).await.unwrap().is_some());

        assert_eq!(req_with_cap(&http, server.port, &cap, reqwest::Method::DELETE, &format!("/v1/projects/{}", project.id), None).await.status(), StatusCode::OK);
        let _ = req_with_cap(&http, server.port, &cap, reqwest::Method::PATCH, "/v1/projects/missing", Some(
            serde_json::to_value(UpdateProjectRequest { name: Some("X".into()), workspace_root: None, instructions: None }).unwrap(),
        )).await;
        server.abort_for_test();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn truncate_from_and_fork_preserve_durable_mmdb_state_across_reload() {
        let (_temp, runtime) = transport_test_runtime().await;
        let (shutdown_tx, server, _cap, _http, client) = cap_server(&runtime, "f").await;
        let paths = runtime.paths().clone();
        let src_id = create_session(&client, None, Some("Fork Source")).await;

        let mut run_ids = Vec::new();
        for (idx, (prompt, reply)) in [("Day 1", "Louvre."), ("Day 2", "Cafes.")].iter().enumerate() {
            run_ids.push(seed_completed_chat_turn(&runtime, &src_id, prompt, reply, 100 + idx as u64).await);
        }
        let forked: crate::runtime::store::ChatSessionSummary = client.post_json(
            &format!("/v1/sessions/{src_id}/fork"),
            &ForkSessionRequest { up_to_run_id: Some(run_ids[0].clone()), title: Some("Branch".into()) },
        ).await.unwrap();
        let fork_id = forked.session_id;
        assert_eq!(client.session(&fork_id).await.unwrap().conversations.len(), 1);

        let truncated: SessionHistoryResponse = client.post_json(
            &format!("/v1/sessions/{src_id}/history"),
            &SessionHistoryRequest::TruncateFrom { run_id: run_ids[1].clone() },
        ).await.unwrap();
        assert!(truncated.removed_messages >= 1);
        let src_snap = client.session(&src_id).await.unwrap();
        let visible_before: Vec<_> = src_snap.conversations.iter().filter(|t| t.disposition == ConversationDisposition::Visible).collect();
        assert_eq!(visible_before.len(), 1);
        assert_eq!(visible_before[0].run_id, run_ids[0]);
        shutdown_tx.send(true).unwrap();
        server.wait_for_shutdown(Duration::from_secs(5)).await.unwrap();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
        drop(runtime);

        let reloaded = Arc::new(Runtime::start::<TransportTestBundle>(&paths).await.unwrap());
        let server2 = TestServer::start(reloaded.clone()).await;
        let reloaded_src = server2.client.session(&src_id).await.unwrap();
        let visible_after: Vec<_> = reloaded_src.conversations.iter().filter(|t| t.disposition == ConversationDisposition::Visible).collect();
        assert_eq!(visible_after.len(), 1);
        assert_eq!(visible_after[0].run_id, run_ids[0]);
        assert_eq!(server2.client.session(&fork_id).await.unwrap().conversations.len(), 1);
        drop(server2);
        reloaded.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_attachments_validate_and_persist_user_message_metadata() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = TestServer::start(runtime.clone()).await;
        let ws = runtime.workspace_root().to_path_buf();
        let (pdf_path, img_path) = (ws.join("itinerary.pdf"), ws.join("map.png"));
        std::fs::write(&pdf_path, b"%PDF-1.4\n").unwrap();
        std::fs::write(&img_path, base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
        ).unwrap()).unwrap();
        let mk = |path: &std::path::Path, is_image| AttachmentRef {
            path: path.to_string_lossy().into_owned(), name: String::new(), mime_type: None, size_bytes: None, is_image,
        };

        let sid = create_session(&server.client, None, Some("Attachments Test")).await;
        let mut bad = ChatSubmission::new("check".into(), "check".into());
        bad.attachments.push(mk(&ws.join("missing.pdf"), false));
        assert!(server.client.submit_chat(&sid, &bad).await.err().unwrap().to_string().contains("400"));

        let mut good = ChatSubmission::new(String::new(), String::new());
        good.attachments = vec![mk(&pdf_path, false), mk(&img_path, true)];
        match server.client.submit_chat(&sid, &good).await.unwrap() {
            ChatResponse::Stream { mut events, .. } => { let _ = drain_events(&mut events).await; events.shutdown().await; }
            _ => panic!("expected live stream"),
        }
        let snap = server.client.session(&sid).await.unwrap();
        match &snap.conversations[0].items[0].content {
            ConversationItemContent::UserMessage { text, attachments } => {
                assert!(text.is_empty() && attachments.len() == 2);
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
    async fn desktop_keymap_settings_round_trip_and_clear() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = TestServer::start(runtime.clone()).await;
        let route = "/v1/settings";
        let table = json!([{"bindings":{"mod+k":null,"mod+p":"miumiu::FocusChat"}}]);
        for clear in [Value::Null, json!([])] {
            let saved: UpdateSettingsResponse = server.client.post_json(route, &json!({"keymap":table})).await.unwrap();
            assert_eq!(json!(saved.settings.keymap), table);
            for bad in [json!(vec![json!({"bindings":{}}); 65]), json!([{"bindings":{"k":"x".repeat(65536)}}])] {
                assert!(server.client.post_json::<UpdateSettingsResponse, _>(route, &json!({"keymap":bad})).await.is_err());
            }
            let read: SettingsSnapshot = server.client.get_json(route, &[]).await.unwrap();
            assert_eq!(json!(read.keymap), table);
            let cleared: UpdateSettingsResponse = server.client.post_json(route, &json!({"keymap":clear})).await.unwrap();
            assert!(cleared.settings.keymap.is_none());
            let disk: Value = serde_json::from_str(&std::fs::read_to_string(&runtime.paths().config).unwrap()).unwrap();
            assert!(disk["desktop"].get("keymap").is_none());
        }
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_get_and_post_mask_keys_validate_and_preserve_existing_secret() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, runtime) = transport_test_runtime().await;
        let server = TestServer::start(runtime.clone()).await;
        let config_path = std::path::PathBuf::from(&runtime.paths().config);
        let mut disk: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        disk["llm"]["providers"]["anthropic"]["apiKey"] = json!("sk-secret-key-9876");
        // An optional `memory` route and section survive settings writes and reloads.
        disk["llm"]["routing"]["memory"] = disk["llm"]["routing"]["chat"].clone();
        disk["memory"] = json!({ "distill": { "turns": 8 } });
        std::fs::write(&config_path, serde_json::to_string_pretty(&disk).unwrap()).unwrap();

        let initial: SettingsSnapshot = server.client.get_json("/v1/settings", &[]).await.unwrap();
        let anthropic = initial.providers.iter().find(|p| p.id == "anthropic").unwrap();
        assert!(anthropic.has_api_key && anthropic.api_key_masked.as_deref() == Some("••••9876"));
        assert!(!serde_json::to_string(&initial).unwrap().contains("sk-secret-key-9876"));

        let res: UpdateSettingsResponse = server.client.post_json("/v1/settings", &UpdateSettingsRequest { appearance: Some("dark".into()), ..Default::default() }).await.unwrap();
        assert!(res.saved && !res.restart_required && res.settings.appearance == "dark");
        assert!(std::fs::read_to_string(&config_path).unwrap().contains("sk-secret-key-9876"));
        assert_eq!(std::fs::metadata(&config_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(server.client.post_json::<UpdateSettingsResponse, _>("/v1/settings", &UpdateSettingsRequest { appearance: Some("neon".into()), ..Default::default() }).await.unwrap_err().to_string().contains("400"));

        // The desktop language is saved beside the appearance, and only as one of its names.
        assert_eq!(initial.language, DesktopLanguage::System);
        let res: UpdateSettingsResponse = server.client.post_json("/v1/settings", &UpdateSettingsRequest { language: Some(DesktopLanguage::Zh), ..Default::default() }).await.unwrap();
        assert!(res.saved && !res.restart_required && res.settings.language == DesktopLanguage::Zh && res.settings.appearance == "dark");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(saved["desktop"], json!({ "appearance": "dark", "language": "zh" }));
        let refused = server.client.post_json::<UpdateSettingsResponse, _>("/v1/settings", &json!({ "language": "fr" })).await.unwrap_err().to_string();
        assert!(refused.contains("422") && refused.contains("language must be"), "{refused}");
        assert_eq!(server.client.get_json::<SettingsSnapshot>("/v1/settings", &[]).await.unwrap().language, DesktopLanguage::Zh);

        let providers = [("anthropic".to_string(), ProviderSettingsPatch { base_url: Some(Some("https://example.invalid/v1".to_string())), ..Default::default() })].into_iter().collect();
        let res2: UpdateSettingsResponse = server.client.post_json("/v1/settings", &UpdateSettingsRequest { providers, ..Default::default() }).await.unwrap();
        assert!(res2.saved && !res2.restart_required && !serde_json::to_string(&res2).unwrap().contains("sk-secret-key-9876"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!((&saved["llm"]["routing"]["memory"], &saved["memory"]["distill"]["turns"]), (&disk["llm"]["routing"]["chat"], &json!(8)));
        assert_eq!(runtime.llm_registry.route_for(TaskType::Memory).unwrap().model, disk["llm"]["routing"]["chat"]["model"].as_str().unwrap());
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn skipped_setup_runtime_starts_and_configures_provider_live_via_settings() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        crate::daemon::setup::persist_skip_setup(&paths).unwrap();
        assert!(crate::daemon::setup::validate_runtime_configuration(&paths).is_ok());

        let runtime = Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap());
        let server = TestServer::start(runtime.clone()).await;
        assert!(!server.client.get_json::<ControlStatus>("/v1/setup/status", &[]).await.unwrap().needs_setup);
        assert!(server.client.bootstrap().await.unwrap().chat_route.is_none());

        let providers = [("openai".to_string(), ProviderSettingsPatch { api_key: Some("sk-live-configured-1234".into()), ..Default::default() })].into_iter().collect();
        let res: UpdateSettingsResponse = server.client.post_json("/v1/settings", &UpdateSettingsRequest { providers, ..Default::default() }).await.unwrap();
        let expected_model = ProviderId::OpenAi.meta().default_model;
        let route = res.settings.chat_route.expect("auto-populated chat route");
        assert!(res.saved && !res.restart_required && route.provider == "openai" && route.model == expected_model);

        let skip_again: SetupResponse = server.client.post_json("/v1/setup/skip", &json!({})).await.unwrap();
        assert!(skip_again.saved && !skip_again.restart_required);
        assert_eq!(server.client.bootstrap().await.unwrap().chat_route.unwrap().model, expected_model);
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[test]
    fn apply_chat_route_update_sets_chat_and_preserves_an_independent_general_route() {
        let mut empty = json!({});
        apply_chat_route_update(empty.as_object_mut().unwrap(), &ModelRouteRequest { provider: "openai".into(), model: "m1".into(), reasoning_effort: None }).unwrap();
        assert_eq!(empty["routing"], json!({
            "chat": { "provider": "openai", "model": "m1" },
            "general": { "provider": "openai", "model": "m1" },
        }));

        let mut llm = json!({
            "routing": {
                "chat": { "provider": "openai", "model": "old" },
                "general": { "provider": "anthropic", "model": "claude" }
            }
        });
        apply_chat_route_update(llm.as_object_mut().unwrap(), &ModelRouteRequest { provider: "codex".into(), model: "new-chat".into(), reasoning_effort: None }).unwrap();
        assert_eq!(llm["routing"]["chat"], json!({ "provider": "codex", "model": "new-chat" }));
        assert_eq!(llm["routing"]["general"], json!({ "provider": "anthropic", "model": "claude" }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_topics_http_sse_and_chat_anchors_work_end_to_end() {
        let (temp, runtime) = transport_test_runtime().await;
        let server = TestServer::start(runtime.clone()).await;
        let session_id = runtime.default_session().await.unwrap().session_id().to_string();

        let empty = server.client.list_topics(&session_id).await.unwrap();
        assert_eq!(empty.session_id, session_id);
        assert!(empty.topics.is_empty());

        let mut events = server.client.runtime_events(&session_id).await.unwrap();
        // Drain initial ResyncRequired frame
        let initial = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(initial.payload, DaemonEventPayload::ResyncRequired));

        let topic_a = runtime
            .topics()
            .create_topic(
                &session_id,
                "Alpha architecture".into(),
                None,
                None,
                miumiu_contracts::topic::TopicRouteSource::ModelRouter,
            )
            .unwrap();
        let topic_b = runtime
            .topics()
            .create_topic(
                &session_id,
                "Beta debugging".into(),
                None,
                None,
                miumiu_contracts::topic::TopicRouteSource::ModelRouter,
            )
            .unwrap();
        runtime
            .topics()
            .bind_item(&session_id, "item-alpha-1", topic_a.topic_id)
            .unwrap();

        let listed = server.client.list_topics(&session_id).await.unwrap();
        assert_eq!(listed.topics.len(), 2);
        assert_eq!(listed.focus_topic_id, Some(topic_b.topic_id));

        let topic_ws = temp.path().join("topic-alpha-ws");
        std::fs::create_dir_all(&topic_ws).unwrap();
        let canonical_ws = std::fs::canonicalize(&topic_ws).unwrap();
        let patched = server
            .client
            .update_topic(
                &session_id,
                topic_a.topic_id,
                &UpdateTopicRequest {
                    title: Some("Alpha v2".into()),
                    workspace_root: Some(Some(topic_ws.to_string_lossy().into_owned())),
                    status: Some(miumiu_contracts::topic::TopicStatus::Suspended),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(patched.title, "Alpha v2");
        assert_eq!(
            patched.workspace_root.as_deref(),
            Some(canonical_ws.to_string_lossy().as_ref())
        );
        assert_eq!(patched.status, miumiu_contracts::topic::TopicStatus::Suspended);

        let mut saw_alpha_patch = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(ev))) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
                if let DaemonEventPayload::TopicUpdated(update) = ev.payload {
                    if update.topic.topic_id == topic_a.topic_id && update.topic.title == "Alpha v2" {
                        assert!(update.source.is_none(), "non-routing patch must omit routing source");
                        assert_eq!(
                            update.focus_topic_id,
                            Some(topic_b.topic_id),
                            "patching non-focused topic_a must preserve authoritative focus on topic_b"
                        );
                        saw_alpha_patch = true;
                        break;
                    }
                }
            }
        }
        assert!(saw_alpha_patch, "GET /v1/events must stream topic_updated for session topics");

        // `/chat` with replyToItemId routes back to topic_a (rehydrating it) without LLM call
        let mut sub = ChatSubmission::new("Follow up on alpha".into(), "Follow up on alpha".into());
        sub.reply_to_item_id = Some("item-alpha-1".into());
        let admitted = server.client.admit_chat(&session_id, &sub).await.unwrap();
        let routed_topic = admitted["request"]["run"]["topicId"].as_str().unwrap();
        assert_eq!(routed_topic, topic_a.topic_id.to_string());

        // The turn ends (the stub provider fails it), and the session list follows.
        let mut saw_sessions = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(ev))) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
                if let DaemonEventPayload::SessionsChanged(sessions) = ev.payload {
                    assert!(sessions.iter().any(|s| s.session_id == session_id && s.turn_count >= 1));
                    saw_sessions = true;
                    break;
                }
            }
        }
        assert!(saw_sessions, "a finished turn must stream sessions_changed");

        // Unknown topicId on /chat returns 400
        let mut bad_sub = ChatSubmission::new("Bad anchor".into(), "Bad anchor".into());
        bad_sub.topic_id = Some(miumiu_core::TopicId::new());
        let err = server.client.admit_chat(&session_id, &bad_sub).await.unwrap_err();
        assert!(err.to_string().contains("400"), "unexpected error: {err}");

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }
}
