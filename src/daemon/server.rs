use crate::agent::types::AgentEvent;
use crate::daemon::memory_wire::{
    capability_matches, digest_hex, validate_request_id, MemoryOperatorRequestV1,
    MemoryOperatorResponseV1, MEMORY_API_VERSION_HEADER, MEMORY_COLLECTION_ID_HEADER,
    MEMORY_CONTENT_DIGEST_HEADER, MEMORY_EXPECTED_REVISION_HEADER, MEMORY_OBSERVED_AT_HEADER,
    MEMORY_OPERATION_ID_HEADER, MEMORY_OPERATOR_API_VERSION, MEMORY_OPERATOR_CAPABILITY_HEADER,
    MEMORY_REQUEST_ID_HEADER, MEMORY_SOURCE_RUN_HEADER, MEMORY_SOURCE_SESSION_HEADER,
    MEMORY_SOURCE_STATE_REVISION_HEADER,
};
use crate::daemon::protocol::{
    ChatNewRequest, CreateProjectRequest, DaemonBootstrap, DaemonEvent, DaemonEventPayload,
    ForkSessionRequest, LimitQuery, ModelRouteRequest, ModelSummary, ProviderSettingsView,
    ProviderSummary, RhaiWorkflowSummary, SessionHistoryRequest, SessionHistoryResponse,
    SessionPageQuery, SessionSnapshot, SettingsSnapshot, ToolExecuteRequest, ToolExecuteResponse,
    UpdateProjectRequest, UpdateSessionRequest, UpdateSettingsRequest, UpdateSettingsResponse,
    WorkflowSummary, WorkspaceFiles, WorkspaceFilesQuery, DAEMON_API_VERSION,
    DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER,
};
use crate::llm::types::ChatContentPart;
use crate::memory::system::{
    MemoryCitation, MemoryResponse, OperatorMemoryCommand, RuntimeMemoryCommand,
};
use crate::runtime::chat_runtime::{Runtime, SessionAgent};
use crate::runtime::graph::model::{
    GraphRun, TemplateCandidate, TemplateRef, WorkflowTemplateVersion,
};
use crate::runtime::graph::store::Stored;
use crate::runtime::graph::{
    DraftCandidateRequest, EffectResolution, GraphRunRequest, InputParameterization,
    PromotionRequest, TemplateManager, TemplateSelector,
};
use crate::runtime::memory_record::{parse_record_ref, record_ref_label};
use crate::tools::types::ToolInvocationContext;
use anyhow::Context;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures::stream::Stream;
use futures::StreamExt;
use mmdb::native_memory::OperationId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[path = "presentation.rs"]
mod presentation;

type ChatEventStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

/// How often to send SSE heartbeat comments (seconds). Keeps the connection
/// alive during long model turns or tool executions.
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
const MAX_GRAPH_INPUT_BYTES: usize = 64 * 1024;
const MAX_GRAPH_OPERATOR_PAYLOAD_BYTES: usize = 256 * 1024;
const MAX_GRAPH_SCHEMA_BYTES: usize = 256 * 1024;
const MAX_GRAPH_INTENT_BYTES: usize = 32 * 1024;
const MAX_GRAPH_DESCRIPTION_BYTES: usize = 32 * 1024;
const MAX_GRAPH_COLLECTION_ITEMS: usize = 128;

/// Sliding-window rate limiter backed by an in-memory `HashMap` of request
/// timestamps keyed by the transport peer address.
///
/// Each call to [`RateLimiter::check`] prunes timestamps older than
/// `window_secs` and compares the remaining count against `limit`.
#[derive(Clone)]
struct RateLimiter {
    inner: Arc<std::sync::Mutex<HashMap<String, Vec<Instant>>>>,
    window_secs: u64,
}

impl RateLimiter {
    fn new(window_secs: u64) -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(HashMap::new())),
            window_secs,
        }
    }

    /// Returns `Ok(())` when the request is within the limit, or
    /// `Err(retry_after_secs)` when the caller is being rate-limited.
    ///
    /// The retry-after value is the number of seconds until the oldest
    /// in-window timestamp expires and a slot frees up.
    fn check(&self, key: &str, limit: usize) -> Result<(), u64> {
        let now = Instant::now();
        let window = Duration::from_secs(self.window_secs);

        let mut map = self.inner.lock().unwrap();
        map.retain(|_, values| {
            values.retain(|&timestamp| now.duration_since(timestamp) < window);
            !values.is_empty()
        });
        let timestamps = map.entry(key.to_string()).or_default();

        if timestamps.len() >= limit {
            let retry_after = timestamps
                .first()
                .map(|&t| {
                    window
                        .checked_sub(now.duration_since(t))
                        .map(|d| d.as_secs().max(1))
                        .unwrap_or(1)
                })
                .unwrap_or(1);
            return Err(retry_after);
        }

        timestamps.push(now);
        Ok(())
    }
}

fn client_ip_from_peer(req: &Request) -> String {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip().to_string())
        .unwrap_or_else(|| "unknown-peer".to_string())
}

/// Rate-limit middleware.
///
/// * `/health` is exempt (no rate limiting).
/// * `/chat*` endpoints: 30 requests per minute per transport peer.
/// * All other endpoints: 60 requests per minute per IP.
///
/// Returns `429 Too Many Requests` with a `Retry-After` header when a limit
/// is exceeded, and emits a `tracing::warn!` event.
async fn rate_limit_middleware(
    State(limiter): State<RateLimiter>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();

    // Health checks must always succeed for load-balancers / monitoring.
    if path == "/health" {
        return next.run(req).await;
    }

    let client_ip = client_ip_from_peer(&req);

    // Per-endpoint limit selection.
    let is_chat = path.starts_with("/chat");
    let is_work_read = req.method() == axum::http::Method::GET
        && (path.starts_with("/v1/work-items") || path == "/v1/attention");
    let limit = if is_chat {
        30
    } else if is_work_read {
        180
    } else {
        60
    };

    // --- Per-IP check (applies to every non-health endpoint) ---
    let ip_key = format!(
        "{}:ip:{}",
        if is_chat {
            "chat"
        } else if is_work_read {
            "work-read"
        } else {
            "other"
        },
        client_ip
    );
    if let Err(retry_after) = limiter.check(&ip_key, limit) {
        tracing::warn!(
            client = %client_ip,
            path = %path,
            limit = limit,
            window_secs = limiter.window_secs,
            "rate limit exceeded (per-IP)"
        );
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", retry_after.to_string())],
            "Too Many Requests",
        )
            .into_response();
    }

    next.run(req).await
}

#[derive(Clone)]
pub(super) struct AuthState {
    pub(super) general_token: Option<String>,
    pub(super) memory_operator_capability: String,
    pub(super) data_root: String,
}

fn requires_local_capability(path: &str) -> bool {
    path != "/health"
}

fn requires_daemon_api_version(path: &str) -> bool {
    path.starts_with("/v1/")
        || path.starts_with("/context/")
        || path.starts_with("/chat")
        || path.starts_with("/graph")
        || path.starts_with("/workflows")
        || path.starts_with("/rhai")
        || matches!(path, "/metrics" | "/reload")
}

/// Require the per-install capability for private control and memory routes,
/// validate versioned control requests, then apply the optional bearer token.
pub(super) async fn auth_middleware(
    State(auth): State<AuthState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    // The /health endpoint is always accessible so monitoring tools can check
    // liveness without credentials. When a client presents a valid health nonce,
    // attach a keyed proof so local clients authenticate the daemon before
    // sending control-plane credentials.
    if req.uri().path() == "/health" {
        let nonce = req
            .headers()
            .get(miumiu_contracts::daemon::DAEMON_HEALTH_NONCE_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|nonce| miumiu_contracts::daemon::is_valid_health_nonce(nonce))
            .map(str::to_owned);
        let mut response = next.run(req).await;
        if let Some(nonce) = nonce {
            let proof = miumiu_contracts::daemon::daemon_identity_proof(
                &auth.memory_operator_capability,
                DAEMON_API_VERSION,
                &auth.data_root,
                &nonce,
            );
            if let Ok(value) = HeaderValue::from_str(&proof) {
                response.headers_mut().insert(
                    HeaderName::from_static(miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER),
                    value,
                );
            }
        }
        return Ok(response);
    }

    if requires_local_capability(req.uri().path()) {
        let presented = req
            .headers()
            .get(MEMORY_OPERATOR_CAPABILITY_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !capability_matches(&auth.memory_operator_capability, presented) {
            tracing::warn!(path = %req.uri().path(), "local daemon capability rejected");
            return Err(StatusCode::UNAUTHORIZED);
        }
    }
    if requires_daemon_api_version(req.uri().path()) {
        let compatible = req
            .headers()
            .get(DAEMON_API_VERSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u32>().ok())
            == Some(DAEMON_API_VERSION);
        if !compatible {
            return Err(StatusCode::UPGRADE_REQUIRED);
        }
    }

    let Some(expected) = auth.general_token.as_ref() else {
        return Ok(next.run(req).await);
    };

    let authorized = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| t == expected)
        .unwrap_or(false);

    if authorized {
        Ok(next.run(req).await)
    } else {
        let client_ip = client_ip_from_peer(&req);
        tracing::warn!(
            client = %client_ip,
            path = %req.uri().path(),
            "auth failure: invalid or missing bearer token"
        );
        Err(StatusCode::UNAUTHORIZED)
    }
}

/// Sanitize an error message for client-facing responses. Strips filesystem
/// paths and API key fragments that may appear in provider SDK error strings.
fn sanitize_error(err: &impl std::fmt::Display) -> String {
    let raw = err.to_string();
    // Remove anything that looks like an absolute filesystem path.
    let sanitized = redact_secret_tokens(&regex_lite(&raw));
    if sanitized.is_empty() {
        "internal error".to_string()
    } else {
        sanitized
    }
}

/// Lightweight path-stripping without pulling in the regex crate.
fn regex_lite(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' {
            // Skip until we hit whitespace or a common delimiter.
            while let Some(&nc) = chars.peek() {
                if nc == ' ' || nc == '\n' || nc == '\t' || nc == ',' || nc == ')' || nc == ']' {
                    break;
                }
                chars.next();
            }
            out.push_str("<path>");
        } else if c == '~' {
            // Skip ~/... paths too.
            if chars.peek() == Some(&'/') {
                chars.next(); // consume /
                while let Some(&nc) = chars.peek() {
                    if nc == ' ' || nc == '\n' || nc == '\t' || nc == ',' || nc == ')' || nc == ']'
                    {
                        break;
                    }
                    chars.next();
                }
                out.push_str("<path>");
            } else {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Sanitize a string error message (for use when the value is already
/// a `&str` rather than a type implementing `Display`).
fn sanitize_error_str(err: &str) -> String {
    let sanitized = redact_secret_tokens(&regex_lite(err));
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
            let normalized = word
                .trim_matches(|character: char| {
                    matches!(character, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']')
                })
                .to_ascii_lowercase();
            let secret = redact_next
                || normalized.starts_with("sk-")
                || normalized.starts_with("ghp_")
                || normalized.starts_with("github_pat_")
                || normalized.starts_with("xoxb-")
                || normalized.starts_with("xoxp-")
                || normalized.starts_with("api_key=")
                || normalized.starts_with("apikey=")
                || normalized.starts_with("access_token=")
                || normalized.starts_with("token=");
            redact_next = normalized == "bearer" || normalized.ends_with("authorization:");
            if secret {
                "<redacted>".to_string()
            } else {
                word.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn empty_json_object() -> Value {
    json!({})
}

fn default_true() -> bool {
    true
}

#[derive(Default)]
struct PresentJsonValue {
    present: bool,
    value: Value,
}

fn deserialize_present_json<'de, D>(deserializer: D) -> Result<PresentJsonValue, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(PresentJsonValue {
        present: true,
        value: Value::deserialize(deserializer)?,
    })
}

fn current_timestamp() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.len() > MAX_GRAPH_ID_BYTES {
        return Err(format!(
            "{label} is {} bytes; maximum is {MAX_GRAPH_ID_BYTES}",
            value.len()
        ));
    }
    Ok(())
}

fn validate_text(label: &str, value: &str, maximum: usize) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.len() > maximum {
        return Err(format!(
            "{label} is {} bytes; maximum is {maximum}",
            value.len()
        ));
    }
    Ok(())
}

fn validate_json_size(label: &str, value: &Value, maximum: usize) -> Result<(), String> {
    let size = serde_json::to_vec(value)
        .map_err(|error| format!("{label} cannot be serialized: {error}"))?
        .len();
    if size > maximum {
        return Err(format!("{label} is {size} bytes; maximum is {maximum}"));
    }
    Ok(())
}

fn validate_json_object(label: &str, value: &Value) -> Result<(), String> {
    if value.is_object() {
        Ok(())
    } else {
        Err(format!("{label} must be a JSON object"))
    }
}

fn bounded_limit(
    label: &str,
    requested: Option<usize>,
    default: usize,
    maximum: usize,
) -> Result<usize, String> {
    let limit = requested.unwrap_or(default);
    if limit == 0 {
        return Err(format!("{label} must be at least 1"));
    }
    if limit > maximum {
        return Err(format!("{label} must not exceed {maximum}"));
    }
    Ok(limit)
}

fn public_json<T: Serialize>(value: &T) -> Value {
    let mut value = serde_json::to_value(value).unwrap_or(Value::Null);
    sanitize_public_json(&mut value);
    value
}

fn sanitize_public_json(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if key.to_ascii_lowercase().ends_with("schema") {
                    sanitize_public_schema(child);
                    continue;
                }
                if key == "toolSchemaHashes" {
                    continue;
                }
                if is_public_secret_key(key) {
                    *child = Value::String("[REDACTED]".to_string());
                    continue;
                }
                if key.eq_ignore_ascii_case("error") {
                    if let Value::String(error) = child {
                        *error = sanitize_error_str(error);
                        continue;
                    }
                }
                if key.eq_ignore_ascii_case("diagnostics") {
                    if let Value::Array(diagnostics) = child {
                        for diagnostic in diagnostics {
                            if let Value::String(message) = diagnostic {
                                *message = sanitize_error_str(message);
                            }
                        }
                    }
                }
                sanitize_public_json(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_public_json(item);
            }
        }
        Value::String(text) => {
            let redacted = redact_secret_tokens(text);
            if redacted.contains("<redacted>") {
                *text = redacted;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn sanitize_public_schema(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            if let Some(Value::Object(properties)) = object.get_mut("properties") {
                for (property_name, property_schema) in properties {
                    if is_public_secret_key(property_name) {
                        if let Value::Object(property_schema) = property_schema {
                            for key in ["default", "const", "enum", "example", "examples"] {
                                property_schema.remove(key);
                            }
                            property_schema.insert("writeOnly".to_string(), Value::Bool(true));
                        }
                    }
                    sanitize_public_schema(property_schema);
                }
            }
            for (key, child) in object {
                if key != "properties" {
                    if matches!(
                        key.as_str(),
                        "default" | "const" | "enum" | "example" | "examples"
                    ) {
                        sanitize_public_json(child);
                    } else {
                        sanitize_public_schema(child);
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_public_schema(item);
            }
        }
        Value::String(text) => {
            let redacted = redact_secret_tokens(text);
            if redacted.contains("<redacted>") {
                *text = redacted;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn is_public_secret_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    matches!(
        normalized.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "apikey"
            | "authorization"
            | "cookie"
            | "sessioncookie"
            | "privatekey"
            | "clientsecret"
            | "accesskey"
            | "secretkey"
            | "credential"
            | "credentials"
    ) || normalized.ends_with("password")
        || normalized.ends_with("passwd")
        || normalized.ends_with("secret")
        || normalized.ends_with("token")
        || normalized.ends_with("apikey")
        || normalized.ends_with("privatekey")
        || normalized.ends_with("clientsecret")
}

fn stored_public_json<T: Serialize>(stored: &Stored<T>) -> Value {
    json!({
        "storeRevision": stored.revision,
        "value": public_json(&stored.value),
    })
}

fn graph_run_summary_json(stored: &Stored<GraphRun>) -> Value {
    let mut summary = json!({
        "storeRevision": stored.revision,
        "runId": stored.value.run_id,
        "threadId": stored.value.thread_id,
        "parentRunId": stored.value.parent_run_id,
        "parentExecutionId": stored.value.parent_execution_id,
        "template": stored.value.template,
        "candidateTest": stored.value.candidate_test,
        "activePlanRevision": stored.value.active_plan_revision,
        "status": stored.value.status,
        "stateRevision": stored.value.state_revision,
        "readyNodeIds": stored.value.ready_node_ids,
        "runningNodeId": stored.value.running_node_id,
        "replanCount": stored.value.replan_count,
        "suspension": stored.value.suspension.as_ref().map(|suspension| json!({
            "reason": suspension.reason,
            "nodeId": suspension.node_id,
        })),
        "startedAtTs": stored.value.started_at_ts,
        "updatedAtTs": stored.value.updated_at_ts,
        "completedAtTs": stored.value.completed_at_ts,
        "error": stored.value.error,
    });
    sanitize_public_json(&mut summary);
    summary
}

fn candidate_summary_json(stored: &Stored<TemplateCandidate>) -> Value {
    let latest_validation = stored.value.validation_reports.last().map(|report| {
        json!({
            "validator": report.validator,
            "passed": report.passed,
            "diagnosticCount": report.diagnostics.len(),
            "testedRunCount": report.tested_run_ids.len(),
            "createdAtTs": report.created_at_ts,
        })
    });
    let mut summary = json!({
        "storeRevision": stored.revision,
        "candidateId": stored.value.candidate_id,
        "revision": stored.value.revision,
        "status": stored.value.status,
        "originRunIds": stored.value.origin_run_ids,
        "intent": stored.value.intent,
        "validationReportCount": stored.value.validation_reports.len(),
        "latestValidation": latest_validation,
        "createdAtTs": stored.value.created_at_ts,
        "updatedAtTs": stored.value.updated_at_ts,
    });
    sanitize_public_json(&mut summary);
    summary
}

fn template_version_summary_json(stored: &Stored<WorkflowTemplateVersion>) -> Value {
    let mut summary = json!({
        "storeRevision": stored.revision,
        "templateId": stored.value.template_id,
        "version": stored.value.version,
        "name": stored.value.name,
        "description": stored.value.description,
        "intent": stored.value.intent,
        "originCandidateId": stored.value.origin_candidate_id,
        "originRunIds": stored.value.origin_run_ids,
        "contentHash": stored.value.content_hash,
        "createdAtTs": stored.value.created_at_ts,
        "publishedAtTs": stored.value.published_at_ts,
    });
    sanitize_public_json(&mut summary);
    summary
}

fn bad_graph_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "ok": false, "error": message.into() })),
    )
        .into_response()
}

fn internal_error(operation: &str, error: &anyhow::Error) -> Response {
    tracing::error!(operation, "daemon operation failed: {error}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({
            "ok": false,
            "operation": operation,
            "error": sanitize_error(error),
        })),
    )
        .into_response()
}

fn feature_unavailable(error: &anyhow::Error) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "ok": false,
            "code": "feature_unavailable",
            "error": sanitize_error(error),
        })),
    )
        .into_response()
}

macro_rules! require_graph {
    ($runtime:expr) => {
        match $runtime.graph_engine() {
            Ok(engine) => engine,
            Err(error) => return feature_unavailable(&error),
        }
    };
}

fn graph_error_status(message: &str) -> StatusCode {
    let message = message.to_ascii_lowercase();
    if message.contains("unknown ")
        || message.contains("does not exist")
        || message.contains(" is missing")
        || message.contains("not found")
    {
        StatusCode::NOT_FOUND
    } else if message.contains("planner llm request failed")
        || message.contains("planner returned")
        || message.contains("planner response")
    {
        StatusCode::BAD_GATEWAY
    } else if message.contains("revision conflict")
        || message.contains("already exists")
        || message.contains("already promoted")
        || message.contains("immutable")
        || message.contains("disabled")
        || message.contains("no active version")
        || message.contains("is not suspended")
        || message.contains("is not active")
        || message.contains("not awaiting")
        || message.contains("unresolved effect")
        || message.contains("cannot manually suspend")
    {
        StatusCode::CONFLICT
    } else if message.contains("not configured") {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_REQUEST
    }
}

fn graph_operation_error(operation: &str, error: &anyhow::Error) -> Response {
    let sanitized = sanitize_error(error);
    tracing::warn!(operation, error = %sanitized, "graph operator request failed");
    (
        graph_error_status(&error.to_string()),
        Json(json!({ "ok": false, "error": sanitized })),
    )
        .into_response()
}

fn graph_internal_error(operation: &str, error: &anyhow::Error) -> Response {
    tracing::error!(
        operation,
        error = %sanitize_error(error),
        "graph API storage request failed"
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "ok": false, "error": "internal error" })),
    )
        .into_response()
}

fn validate_template_inputs(
    template: &WorkflowTemplateVersion,
    inputs: &Value,
) -> Result<(), String> {
    validate_json_size("inputs", inputs, MAX_GRAPH_INPUT_BYTES)?;
    let validator = jsonschema::Validator::new(&template.input_schema)
        .map_err(|error| format!("template input schema is invalid: {error}"))?;
    validator
        .validate(inputs)
        .map_err(|_| "inputs do not match template schema".to_string())
}

#[derive(Deserialize)]
struct ChatRequest {
    #[serde(default, rename = "inputKind", alias = "input_kind")]
    input_kind: crate::harness::inbox::InputKind,
    #[serde(default)]
    harness: crate::harness::HarnessSelection,
    #[serde(
        default,
        rename = "messageId",
        alias = "request_id",
        alias = "requestId"
    )]
    message_id: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default, rename = "canonicalMessage")]
    canonical_message: Option<String>,
    #[serde(default, rename = "modelMessage")]
    model_message: Option<String>,
    #[serde(default)]
    messages: Vec<IncomingChatMessage>,
    #[serde(default)]
    attachments: Vec<crate::runtime::conversation::AttachmentRef>,
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct IncomingChatMessage {
    role: String,
    content: IncomingChatContent,
}

#[derive(Deserialize)]
struct MemorySearchQuery {
    #[serde(default)]
    q: String,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryRetractRequest {
    expected_revision: u64,
}

#[derive(Deserialize)]
struct RunsQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphRunsQuery {
    limit: Option<usize>,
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
    #[serde(default, deserialize_with = "deserialize_present_json")]
    output: PresentJsonValue,
    #[serde(default)]
    external_receipt_id: Option<String>,
    #[serde(default)]
    retry: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateListQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateParameterizationRequest {
    node_id: String,
    target_pointer: String,
    input_pointer: String,
    #[serde(default)]
    schema: Option<Value>,
    #[serde(default = "default_true")]
    required: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateDraftBody {
    #[serde(default)]
    candidate_id: Option<String>,
    origin_run_id: String,
    intent: String,
    #[serde(default)]
    parameterizations: Vec<CandidateParameterizationRequest>,
    #[serde(default)]
    input_schema: Option<Value>,
    #[serde(default)]
    state_schema: Option<Value>,
    #[serde(default)]
    output_schema: Option<Value>,
    #[serde(default)]
    tool_schema_hashes: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateValidationBody {
    expected_revision: u64,
    #[serde(default)]
    tested_run_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateTestRunBody {
    thread_id: String,
    #[serde(default = "empty_json_object")]
    inputs: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidatePromotionBody {
    expected_revision: u64,
    template_id: String,
    name: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateListQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateVersionListQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateActivateBody {
    version: u64,
    expected_revision: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateRollbackBody {
    target_version: u64,
    expected_revision: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateDisableBody {
    expected_revision: u64,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "selector",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum TemplateInvocationSelector {
    Active,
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

#[derive(Deserialize)]
#[serde(untagged)]
enum IncomingChatContent {
    Text(String),
    Parts(Vec<ChatContentPart>),
}

pub struct ChatServer {
    pub port: u16,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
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

pub(super) fn setup_error(error: &anyhow::Error) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":sanitize_error(error)})),
    )
        .into_response()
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

async fn bootstrap_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    let providers = runtime
        .llm_registry
        .list_providers()
        .into_iter()
        .filter(|provider| runtime.router().has_provider(provider.id))
        .map(|provider| ProviderSummary {
            id: provider.id,
            key_source: provider.key_source.clone(),
            enabled: provider.enabled,
            authenticated: provider.is_authenticated(),
            model_count: provider.model_count,
        })
        .collect();
    let models = runtime
        .llm_registry
        .list_models(None)
        .into_iter()
        .filter(|model| runtime.router().has_provider(model.info.provider))
        .map(|model| {
            let provider = runtime.llm_registry.provider(model.info.provider);
            ModelSummary {
                info: model.info.clone(),
                source: model.source,
                selectable: provider.is_some_and(|entry| entry.enabled && entry.is_authenticated()),
            }
        })
        .collect();
    let projects = match runtime.store.list_projects().await {
        Ok(projects) => projects,
        Err(error) => return internal_error("bootstrapProjects", &error),
    };
    let sessions = match runtime.store.list_chat_sessions(100).await {
        Ok(sessions) => sessions,
        Err(error) => return internal_error("bootstrapSessions", &error),
    };
    let mcp = match runtime.mcp_manager() {
        Ok(manager) => manager.get_statuses().await,
        Err(_) => Vec::new(),
    };
    let (workflows, rhai_workflows) = runtime
        .workflow_runner_if_available()
        .map(|runner| {
            (
                runner
                    .definitions()
                    .iter()
                    .map(|definition| WorkflowSummary {
                        id: definition.id.clone(),
                        enabled: definition.enabled,
                    })
                    .collect(),
                runner
                    .rhai_scripts()
                    .iter()
                    .map(|script| RhaiWorkflowSummary {
                        name: script.name.clone(),
                        path: script.path.clone(),
                    })
                    .collect(),
            )
        })
        .unwrap_or_default();
    let mut response = Json(DaemonBootstrap {
        api_version: DAEMON_API_VERSION,
        process_id: std::process::id(),
        bundle_name: runtime.bundle_name().to_string(),
        compiled_features: runtime
            .compiled_features()
            .iter()
            .map(|id| (*id).into())
            .collect(),
        data_root: runtime.paths().root.clone(),
        workspace_root: runtime.workspace_root().to_string_lossy().into_owned(),
        default_session_id: runtime.default_session().session_id().to_string(),
        feature_snapshot: runtime.feature_snapshot().clone(),
        tools: runtime.default_session().agent.tool_definitions(),
        projects,
        sessions,
        tasks: runtime.task_broker.snapshot(),
        sub_agents: runtime.sub_agents.snapshot(),
        providers,
        models,
        chat_route: runtime
            .llm_registry
            .route_for(crate::llm::types::TaskType::Chat),
        metrics: runtime.metrics.snapshot(),
        mcp,
        skills: runtime.skills().to_vec(),
        workflows,
        rhai_workflows,
    })
    .into_response();
    response.headers_mut().insert(
        HeaderName::from_static(DAEMON_API_VERSION_HEADER),
        HeaderValue::from(DAEMON_API_VERSION),
    );
    response
}

async fn working_context_handler(
    State(runtime): State<Arc<Runtime>>,
    Path((session, run)): Path<(String, String)>,
) -> Response {
    if validate_identifier("session", &session).is_err()
        || validate_identifier("run", &run).is_err()
    {
        return bad_graph_request("invalid session or run");
    }
    match runtime.context.chat_working_context(&session, &run).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => internal_error("readWorkingContext", &error),
    }
}

async fn session_snapshot_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Query(query): Query<SessionPageQuery>,
) -> Response {
    let session = match runtime.try_create_session(&session_id).await {
        Ok(session) => session,
        Err(error) => return graph_operation_error("openSession", &error),
    };
    if let Some(intake) = runtime.work_intake() {
        if let Err(error) = intake.repair_session(&session_id).await {
            return internal_error("repairWorkReceipts", &error);
        }
    }
    match presentation::session_page(
        session_id,
        &runtime.context,
        session.agent.tool_definitions(),
        query.cursor.as_deref(),
    ).await {
        Ok(page) => Json(page).into_response(),
        Err(error) if error.downcast_ref::<presentation::StaleSessionCursor>().is_some() => {
            (StatusCode::CONFLICT, Json(json!({"error":"session changed during pagination; reload from the first page"}))).into_response()
        }
        Err(error) => bad_graph_request(error.to_string()),
    }
}

async fn session_clear_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
) -> Response {
    let Some(session) = runtime.get_session(&session_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown session" })),
        )
            .into_response();
    };
    let Some(_history_guard) = session.try_lock_history() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "session has an active turn" })),
        )
            .into_response();
    };
    if let Err(error) = runtime.clear_chat_session_data(&session_id).await {
        return internal_error("clearSession", &error);
    }
    session.agent.reset_history().await;
    Json(json!({ "ok": true, "sessionId": session_id })).into_response()
}

async fn session_history_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<SessionHistoryRequest>,
) -> Response {
    let session = match runtime.get_session(&session_id).await {
        Some(session) => session,
        None => {
            let exists = match runtime.store.get_chat_session_summary(&session_id).await {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(error) => return internal_error("loadSession", &error),
            };
            if !exists {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "ok": false, "error": "unknown session" })),
                )
                    .into_response();
            }
            match runtime.try_create_session(&session_id).await {
                Ok(session) => session,
                Err(error) => return internal_error("openSession", &error),
            }
        }
    };
    let Some(_history_guard) = session.try_lock_history() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "session has an active turn" })),
        )
            .into_response();
    };
    match request {
        SessionHistoryRequest::Undo => {
            let turns = match runtime.store.load_conversation_turns(&session_id).await {
                Ok(turns) => turns,
                Err(error) => return internal_error("loadConversation", &error),
            };
            let Some(turn_index) = turns.iter().rposition(|turn| {
                turn.disposition
                    == crate::runtime::conversation::ConversationDisposition::Visible
                    && turn.items.iter().any(|item| {
                        matches!(
                            item.content,
                            crate::runtime::conversation::ConversationItemContent::UserMessage { .. }
                        )
                    })
            }) else {
                return Json(SessionHistoryResponse {
                    input: None,
                    removed_messages: 0,
                    compaction_requested: false,
                })
                .into_response();
            };
            let turn = &turns[turn_index];
            let input = turn.items.iter().find_map(|item| match &item.content {
                crate::runtime::conversation::ConversationItemContent::UserMessage { text, .. } => {
                    Some(text.clone())
                }
                _ => None,
            });
            let persisted_turn_id = match runtime
                .store
                .persisted_chat_history_turn_id(&session_id)
                .await
            {
                Ok(turn_id) => turn_id,
                Err(error) => return internal_error("loadModelHistory", &error),
            };
            let current_messages = session.agent.messages().await;
            let last_user_text = current_messages
                .iter()
                .rev()
                .find(|message| message.role() == "user")
                .map(crate::llm::types::ChatMessage::text_for_storage);
            let original_history = session.agent.snapshot_history_state().await;
            let removed = if turn.run_kind == crate::runtime::run::RunKind::Chat
                && persisted_turn_id.as_deref() == Some(turn.run_id.as_str())
                && input.as_deref() == last_user_text.as_deref()
            {
                session.agent.remove_last_user_turn().await
            } else {
                false
            };
            let messages = if removed {
                Some(session.agent.messages().await)
            } else {
                None
            };
            let remaining_last_user = messages.as_deref().and_then(|messages| {
                messages
                    .iter()
                    .rev()
                    .find(|message| message.role() == "user")
                    .map(crate::llm::types::ChatMessage::text_for_storage)
            });
            let previous_turn_id = remaining_last_user
                .as_deref()
                .and_then(|last_user| {
                    turns[..turn_index].iter().rev().find(|candidate| {
                        candidate.disposition
                            == crate::runtime::conversation::ConversationDisposition::Visible
                            && candidate.run_kind == crate::runtime::run::RunKind::Chat
                            && candidate.items.iter().any(|item| {
                                matches!(
                                    &item.content,
                                    crate::runtime::conversation::ConversationItemContent::UserMessage { text, .. }
                                        if text == last_user
                                )
                            })
                    })
                })
                .map(|candidate| candidate.run_id.as_str())
                .unwrap_or("undo-empty");
            match runtime
                .store
                .commit_session_undo(
                    &session_id,
                    &turn.run_id,
                    messages
                        .as_deref()
                        .map(|messages| (previous_turn_id, messages)),
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    if removed {
                        session.agent.restore_history_state(original_history).await;
                    }
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "ok": false, "error": "conversation turn changed" })),
                    )
                        .into_response();
                }
                Err(error) => {
                    if removed {
                        session.agent.restore_history_state(original_history).await;
                    }
                    return internal_error("persistUndo", &error);
                }
            }
            Json(SessionHistoryResponse {
                input,
                removed_messages: usize::from(removed),
                compaction_requested: false,
            })
            .into_response()
        }
        SessionHistoryRequest::Compact { keep_recent } => {
            if keep_recent == 0 || keep_recent > 1_000 {
                return bad_graph_request("keepRecent must be in 1..=1000");
            }
            match runtime.context.request_compaction(&session_id).await {
                Ok(requested) => Json(SessionHistoryResponse {
                    input: None,
                    removed_messages: 0,
                    compaction_requested: requested,
                })
                .into_response(),
                Err(error) => internal_error("requestCompaction", &error),
            }
        }
        SessionHistoryRequest::TruncateFrom { run_id } => {
            let removed = match runtime
                .store
                .truncate_conversation_from(&session_id, &run_id)
                .await
            {
                Ok(removed) => removed,
                Err(error) => {
                    let msg = error.to_string();
                    if msg.contains("not found") {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({ "ok": false, "error": msg })),
                        )
                            .into_response();
                    }
                    return internal_error("truncateSession", &error);
                }
            };
            match runtime.context.restore_window(&session_id).await {
                Ok(window) => session.agent.restore_model_window(window).await,
                Err(error) => return internal_error("restoreTruncatedWindow", &error),
            }
            broadcast_sessions(&runtime).await;
            Json(SessionHistoryResponse {
                input: None,
                removed_messages: removed,
                compaction_requested: false,
            })
            .into_response()
        }
    }
}

async fn fork_session_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let request: ForkSessionRequest = if body.is_empty() {
        ForkSessionRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => return bad_graph_request(format!("invalid fork request: {error}")),
        }
    };
    if let Some(session) = runtime.get_session(&session_id).await {
        if session.try_lock_history().is_none() {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": "session has an active turn" })),
            )
                .into_response();
        }
    }
    match runtime
        .store
        .fork_session(&session_id, request.up_to_run_id.as_deref(), request.title)
        .await
    {
        Ok(summary) => {
            broadcast_sessions(&runtime).await;
            (StatusCode::CREATED, Json(summary)).into_response()
        }
        Err(error) => {
            let msg = error.to_string();
            if msg.contains("unknown session") || msg.contains("not found") {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "ok": false, "error": msg })),
                )
                    .into_response()
            } else if msg.contains("running") {
                (
                    StatusCode::CONFLICT,
                    Json(json!({ "ok": false, "error": msg })),
                )
                    .into_response()
            } else {
                bad_graph_request(msg)
            }
        }
    }
}

async fn execute_tool_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<ToolExecuteRequest>,
) -> Response {
    if let Err(error) = validate_identifier("operationId", &request.operation_id) {
        return bad_graph_request(error);
    }
    let Some(session) = runtime.get_session(&request.session_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown session" })),
        )
            .into_response();
    };
    let _operation_guard = session.lock_operation().await;
    if let Err(error) = session.sync_project_workspace_tools() {
        return internal_error("syncWorkspaceTools", &error);
    }
    execute_tool_request(&runtime, &session, request).await
}

async fn execute_tool_request(
    runtime: &Runtime,
    session: &SessionAgent,
    request: ToolExecuteRequest,
) -> Response {
    let claimed = match claim_operation(
        runtime,
        "daemon.tool_operations",
        &request.operation_id,
        &request,
    ) {
        Ok(claimed) => claimed,
        Err(error) => return operation_conflict(&error.to_string()),
    };
    let arguments_json = serde_json::to_string(&request.input).unwrap_or_default();
    match runtime.store.get_tool_call(&request.operation_id).await {
        Ok(Some(call))
            if call.session_id != request.session_id
                || call.tool_name != request.tool
                || call.arguments_json.as_deref() != Some(arguments_json.as_str()) =>
        {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": "operationId belongs to another request" })),
            )
                .into_response();
        }
        Ok(Some(call)) if call.completed_at_ts.is_none() => {
            // The original can have committed before its operational receipt.
            // Replay that exact visible result after acknowledgement loss.
            if let Some(result) = call.result_json.as_deref().and_then(|value| {
                serde_json::from_str::<crate::tools::types::ToolResult>(value).ok()
            }) {
                if let Err(error) = runtime
                    .store
                    .record_tool_call_end(
                        &request.operation_id,
                        call.result_json.as_deref().unwrap_or_default(),
                        result.outcome,
                        result.error.as_deref(),
                    )
                    .await
                {
                    return internal_error("recoverToolCompletion", &error);
                }
                return Json(ToolExecuteResponse {
                    operation_id: request.operation_id,
                    result,
                })
                .into_response();
            }
            let result = crate::tools::types::ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: Value::Null,
                outcome: crate::tools::types::ToolOutcome::dispatched_failure(call.effect_contract),
                error: Some("tool operation was interrupted before durable completion".to_string()),
            };
            if let Err(error) = complete_direct_tool(runtime, session, &request, &result).await {
                return internal_error("recordInterruptedTool", &error);
            }
            return Json(ToolExecuteResponse {
                operation_id: request.operation_id,
                result,
            })
            .into_response();
        }
        Ok(Some(call)) => {
            let result = call
                .result_json
                .as_deref()
                .and_then(|value| serde_json::from_str(value).ok());
            let Some(result) = result else {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "ok": false,
                        "error": "tool operation completed without a replayable result"
                    })),
                )
                    .into_response();
            };
            return Json(ToolExecuteResponse {
                operation_id: request.operation_id,
                result,
            })
            .into_response();
        }
        Ok(None) if !claimed => {
            return operation_conflict("tool operation receipt is unavailable; this operationId cannot be dispatched again");
        }
        Ok(None) => {}
        Err(error) => return internal_error("loadToolOperation", &error),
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
        return Json(ToolExecuteResponse {
            operation_id: request.operation_id,
            result: crate::tools::types::ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: Value::Null,
                outcome: crate::tools::types::ToolOutcome::RejectedBeforeDispatch,
                error: Some(format!(
                    "tool is not available in this feature scope: {}",
                    request.tool
                )),
            },
        })
        .into_response();
    };
    let operation_id = request.operation_id.clone();
    if let Err(error) = runtime
        .store
        .create_tool_call_start_with_memory_exposure(
            &request.session_id,
            &operation_id,
            &operation_id,
            &request.tool,
            &request.input,
            tool.effect,
            tool.memory_exposure.clone(),
        )
        .await
    {
        if runtime
            .store
            .get_tool_call(&operation_id)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false,
                    "error": "tool operation was claimed concurrently; retry with the same operationId"
                })),
            )
                .into_response();
        }
        return internal_error("recordToolStart", &error);
    }
    let start = AgentEvent::ToolStart {
        tool_name: request.tool.clone(),
        tool_call_id: operation_id.clone(),
        arguments: request.input.clone(),
        effect_contract: tool.effect,
        memory_exposure: tool.memory_exposure.clone(),
    };
    let start = match serde_json::to_value(start) {
        Ok(start) => start,
        Err(error) => return internal_error("serializeDirectTool", &error.into()),
    };
    if let Err(error) = runtime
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
    {
        return internal_error("recordDirectToolOriginal", &error);
    }
    let result = match snapshot
        .execute(&request.tool, &request.input, &context)
        .await
    {
        Ok(result) => result,
        Err(error) => crate::tools::types::ToolResult {
            context_sources: Vec::new(),
            success: false,
            output: Value::Null,
            outcome: crate::tools::types::ToolOutcome::dispatched_failure(tool.effect),
            error: Some(sanitize_error(&error)),
        },
    };
    if let Err(error) = complete_direct_tool(runtime, session, &request, &result).await {
        return internal_error("recordToolEnd", &error);
    }
    Json(ToolExecuteResponse {
        operation_id,
        result,
    })
    .into_response()
}

async fn complete_direct_tool(
    runtime: &Runtime,
    session: &SessionAgent,
    request: &ToolExecuteRequest,
    result: &crate::tools::types::ToolResult,
) -> anyhow::Result<()> {
    use crate::tools::types::ToolOutcome as RuntimeOutcome;
    use mmdb::context::{HistoryKind, ToolOutcome};
    let run = crate::runtime::run::RunContext::external(
        &request.session_id,
        &request.operation_id,
        session.feature_snapshot(),
    );
    let serialized = serde_json::to_string(result)?;
    let outcome = match result.outcome {
        RuntimeOutcome::Succeeded => ToolOutcome::Succeeded,
        RuntimeOutcome::RejectedBeforeDispatch => ToolOutcome::RejectedBeforeDispatch,
        RuntimeOutcome::FailedNoEffect => ToolOutcome::FailedNoEffect,
        RuntimeOutcome::EffectUnknown => ToolOutcome::EffectUnknown,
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

/// Keep only the request digest in an execution namespace. Clearing a view or
/// retracting original content must not allow an external effect to run twice.
fn claim_operation(
    runtime: &Runtime,
    namespace: &str,
    operation_id: &str,
    request: &impl Serialize,
) -> anyhow::Result<bool> {
    let state = runtime.store.shared_state();
    let digest = blake3::hash(&serde_json::to_vec(request)?)
        .to_hex()
        .to_string();
    let value = json!({"requestDigest":digest});
    if let Some(previous) = state.get(namespace, operation_id)? {
        anyhow::ensure!(
            previous.value == value,
            "operationId belongs to another request"
        );
        return Ok(false);
    }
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

fn operation_conflict(error: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"ok":false,"error":error})),
    )
        .into_response()
}

async fn session_notice_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<crate::daemon::protocol::SessionNoticeRequest>,
) -> Response {
    use crate::runtime::conversation::{
        ConversationItemContent, ConversationStatus, ConversationTurnRecord,
    };
    if let Err(error) = validate_text("notice", &request.text, MAX_GRAPH_DESCRIPTION_BYTES) {
        return bad_graph_request(error);
    }
    let Some(session) = runtime.get_session(&session_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"unknown session"})),
        )
            .into_response();
    };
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
    match runtime.store.upsert_conversation_turn(&turn).await {
        Ok(()) => Json(turn).into_response(),
        Err(error) => internal_error("persistNotice", &error),
    }
}

async fn session_command_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<crate::daemon::protocol::SessionCommandRequest>,
) -> Response {
    use crate::daemon::protocol::SessionCommand;
    use crate::runtime::conversation::{
        ConversationItemContent, ConversationItemRecord, ConversationStatus, ConversationTurnRecord,
    };
    use crate::runtime::run::RunKind;
    if let Err(error) = validate_identifier("operationId", &request.operation_id) {
        return bad_graph_request(error);
    }
    let (kind, input, content) = match &request.command {
        SessionCommand::Shell { input } => {
            if let Err(error) = validate_text("shell input", input, MAX_GRAPH_GOAL_BYTES) {
                return bad_graph_request(error);
            }
            let Some(command) = input
                .strip_prefix('!')
                .map(str::trim)
                .filter(|command| !command.is_empty())
            else {
                return bad_graph_request("shell input must start with ! and include a command");
            };
            (
                RunKind::Task,
                input.clone(),
                ConversationItemContent::Command {
                    command: command.to_string(),
                    output: String::new(),
                    exit_code: None,
                },
            )
        }
        SessionCommand::Workflow { name } => {
            if let Err(error) = validate_identifier("workflow name", name) {
                return bad_graph_request(error);
            }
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
            if let Err(error) = validate_identifier("graph run", run_id)
                .and_then(|_| validate_text("input", input, MAX_GRAPH_GOAL_BYTES))
            {
                return bad_graph_request(error);
            }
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
    let Some(session) = runtime.get_session(&session_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"unknown session"})),
        )
            .into_response();
    };
    let Some(_guard) = session.try_lock_history() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"session has an active operation"})),
        )
            .into_response();
    };
    let claimed = match claim_operation(
        &runtime,
        "daemon.session_commands",
        &request.operation_id,
        &json!({"sessionId":session_id,"command":request.command}),
    ) {
        Ok(claimed) => claimed,
        Err(error) => return operation_conflict(&error.to_string()),
    };
    match runtime
        .store
        .get_conversation_turn(&session_id, &request.operation_id)
        .await
    {
        Ok(Some(turn)) => {
            if turn.run_kind != kind || !turn.items.iter().any(|item| matches!(&item.content, ConversationItemContent::UserMessage { text, .. } if text == &input)) {
                return (StatusCode::CONFLICT, Json(json!({"error":"operationId belongs to another command"}))).into_response();
            }
            if matches!(
                turn.status,
                ConversationStatus::Running | ConversationStatus::Interrupted
            ) {
                return (StatusCode::CONFLICT, Json(json!({"error":"command has no durable completion; inspect its operation receipt before retrying"}))).into_response();
            }
            return Json(turn).into_response();
        }
        Ok(None) if !claimed => {
            return operation_conflict(
                "command original is unavailable; this operationId cannot be dispatched again",
            );
        }
        Ok(None) => {}
        Err(error) => return internal_error("readSessionCommand", &error),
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
    // Persist the claim before dispatch. A retry with this identity must never
    // rerun a command whose external effect may already have happened.
    if let Err(error) = runtime.store.upsert_conversation_turn(&turn).await {
        return internal_error("claimSessionCommand", &error);
    }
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
                        input: json!({"command":input[1..].trim()}),
                    },
                )
                .await;
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), MAX_CHAT_BODY_BYTES).await?;
                anyhow::ensure!(
                    status.is_success(),
                    "tool operation returned HTTP {status}; inspect its operation receipt"
                );
                let response: ToolExecuteResponse = serde_json::from_slice(&bytes)?;
                if let ConversationItemContent::Command {
                    output, exit_code, ..
                } = &mut turn.items[1].content
                {
                    *output = [
                        response.result.output["stdout"]
                            .as_str()
                            .unwrap_or_default(),
                        response.result.output["stderr"]
                            .as_str()
                            .unwrap_or_default(),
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
                let response = graph_run_detail_handler(
                    Path(run_id.clone()),
                    State(runtime.clone()),
                    Query(GraphRunDetailQuery {
                        after_event: None,
                        events_limit: Some(50),
                        node_executions_limit: Some(50),
                        effects_limit: Some(50),
                    }),
                )
                .await;
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), MAX_CHAT_BODY_BYTES).await?;
                anyhow::ensure!(status.is_success(), "graph snapshot returned HTTP {status}");
                let value: Value = serde_json::from_slice(&bytes)?;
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
    turn.error = execution.err().map(|error| sanitize_error(&error));
    turn.completed_at_ts = Some(now);
    turn.items[1].status = turn.status;
    turn.items[1].revision += 1;
    turn.items[1].completed_at_ts = Some(now);
    match runtime.store.upsert_conversation_turn(&turn).await {
        Ok(()) => Json(turn).into_response(),
        Err(error) => internal_error("completeSessionCommand", &error),
    }
}

async fn tool_call_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(tool_call_id): Path<String>,
) -> Response {
    match runtime.store.get_tool_call(&tool_call_id).await {
        Ok(Some(call)) => Json(call).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown tool call" })),
        )
            .into_response(),
        Err(error) => internal_error("getToolCall", &error),
    }
}

async fn recent_logs_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<LimitQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(20).min(1_000);
    let turns = match runtime.run_log.recent_turns(limit).await {
        Ok(turns) => turns,
        Err(error) => return internal_error("listTurns", &error),
    };
    let tools = match runtime.run_log.recent_tool_calls(limit).await {
        Ok(tools) => tools,
        Err(error) => return internal_error("listToolCalls", &error),
    };
    Json(super::protocol::RecentLogs { turns, tools }).into_response()
}

async fn catalog_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<CatalogQuery>,
) -> Response {
    let provider = match query.provider {
        Some(provider) => match crate::llm::types::ProviderId::from_route_name(&provider) {
            Some(provider) => Some(provider),
            None => return bad_graph_request(format!("unknown provider `{provider}`")),
        },
        None => None,
    };
    let models = runtime
        .llm_registry
        .list_models(provider)
        .into_iter()
        .filter(|model| runtime.router().has_provider(model.info.provider))
        .map(|model| ModelSummary {
            info: model.info.clone(),
            source: model.source,
            selectable: runtime
                .llm_registry
                .provider(model.info.provider)
                .is_some_and(|entry| entry.enabled && entry.is_authenticated()),
        })
        .collect::<Vec<_>>();
    Json(json!({ "models": models })).into_response()
}

async fn catalog_refresh_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    match crate::llm::catalog::refresh::refresh(runtime.paths()).await {
        Ok(summary) => Json(json!({ "ok": true, "summary": summary })).into_response(),
        Err(error) => internal_error("catalogRefresh", &error),
    }
}

async fn catalog_diff_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    match crate::llm::catalog::refresh::diff(runtime.paths()).await {
        Ok(summary) => Json(json!({ "ok": true, "summary": summary })).into_response(),
        Err(error) => internal_error("catalogDiff", &error),
    }
}

async fn catalog_reset_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    match crate::llm::catalog::refresh::reset(runtime.paths()) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(error) => internal_error("catalogReset", &error),
    }
}

async fn plugins_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    let config = match crate::runtime::config::load_plugins_config(runtime.paths()) {
        Ok(config) => config,
        Err(error) => {
            let error = anyhow::Error::new(error);
            return internal_error("loadPluginConfig", &error);
        }
    };
    let config_dir = std::path::Path::new(&runtime.paths().config)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let report = crate::plugins::inspect_plugin_paths(
        &config.paths,
        config_dir,
        std::path::Path::new(&runtime.paths().plugins_data_dir),
    );
    Json(json!({
        "plugins": report.plugins,
        "diagnostics": report.diagnostics,
    }))
    .into_response()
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

async fn list_projects_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    match runtime.store.list_projects().await {
        Ok(projects) => Json(json!({ "projects": projects })).into_response(),
        Err(error) => internal_error("listProjects", &error),
    }
}

async fn create_project_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<CreateProjectRequest>,
) -> Response {
    match runtime
        .store
        .create_project(&request.name, request.workspace_root, request.instructions)
        .await
    {
        Ok(project) => {
            broadcast_projects(&runtime).await;
            (StatusCode::CREATED, Json(project)).into_response()
        }
        Err(error) => bad_graph_request(error.to_string()),
    }
}

async fn update_project_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectRequest>,
) -> Response {
    match runtime
        .store
        .update_project(
            &project_id,
            request.name,
            request.workspace_root,
            request.instructions,
        )
        .await
    {
        Ok(Some(project)) => {
            broadcast_projects(&runtime).await;
            Json(project).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown project" })),
        )
            .into_response(),
        Err(error) => bad_graph_request(error.to_string()),
    }
}

async fn delete_project_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(project_id): Path<String>,
) -> Response {
    match runtime.store.delete_project(&project_id).await {
        Ok(true) => {
            broadcast_projects(&runtime).await;
            broadcast_sessions(&runtime).await;
            Json(json!({ "ok": true, "deleted": true })).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown project" })),
        )
            .into_response(),
        Err(error) => internal_error("deleteProject", &error),
    }
}

async fn update_session_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<UpdateSessionRequest>,
) -> Response {
    match runtime
        .store
        .update_session_metadata(&session_id, request.title, request.project_id)
        .await
    {
        Ok(Some(summary)) => {
            broadcast_sessions(&runtime).await;
            Json(summary).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown session" })),
        )
            .into_response(),
        Err(error) => {
            let message = error.to_string();
            if message.contains("persistent work") {
                (
                    StatusCode::CONFLICT,
                    Json(json!({ "ok": false, "error": message })),
                )
                    .into_response()
            } else {
                bad_graph_request(message)
            }
        }
    }
}

async fn delete_session_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
) -> Response {
    let live = runtime.get_session(&session_id).await;
    let _history_guard = match live.as_ref() {
        Some(session) => match session.try_lock_history() {
            Some(guard) => Some(guard),
            None => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "ok": false, "error": "session has an active turn" })),
                )
                    .into_response();
            }
        },
        None => None,
    };
    match runtime.store.delete_session(&session_id).await {
        Ok(true) => {
            runtime.drop_session(&session_id).await;
            broadcast_sessions(&runtime).await;
            Json(json!({ "ok": true, "deleted": true })).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown session" })),
        )
            .into_response(),
        Err(error) => {
            let message = error.to_string();
            if message.contains("persistent work") {
                (
                    StatusCode::CONFLICT,
                    Json(json!({ "ok": false, "error": message })),
                )
                    .into_response()
            } else {
                internal_error("deleteSession", &error)
            }
        }
    }
}

async fn workspace_files_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<WorkspaceFilesQuery>,
) -> Response {
    fn collect(root: &std::path::Path, dir: &std::path::Path, depth: usize, out: &mut Vec<String>) {
        if depth > 16 || out.len() >= 5_000 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut directories = Vec::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_file() {
                if let Ok(relative) = path.strip_prefix(root) {
                    out.push(relative.to_string_lossy().replace('\\', "/"));
                }
            } else if file_type.is_dir()
                && !matches!(
                    name.as_str(),
                    "target" | "node_modules" | "dist" | "build" | "coverage"
                )
            {
                directories.push(path);
            }
        }
        directories.sort();
        for directory in directories {
            collect(root, &directory, depth + 1, out);
        }
    }

    let root: std::path::PathBuf = if let Some(project_id) = query
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        match runtime.store.get_project(project_id).await {
            Ok(Some(project)) => project
                .workspace_root
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| runtime.workspace_root().to_path_buf()),
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "ok": false, "error": "unknown project" })),
                )
                    .into_response();
            }
            Err(error) => return internal_error("loadProjectWorkspace", &error),
        }
    } else if let Some(session_id) = query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        match runtime.store.session_project(session_id).await {
            Ok(Some(project)) => project
                .workspace_root
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| runtime.workspace_root().to_path_buf()),
            Ok(None) => runtime.workspace_root().to_path_buf(),
            Err(error) => return internal_error("loadSessionWorkspace", &error),
        }
    } else {
        runtime.workspace_root().to_path_buf()
    };

    let mut files = Vec::new();
    collect(&root, &root, 0, &mut files);
    files.sort();
    files.dedup();
    if let Some(filter) = query
        .query
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let needle = filter.to_lowercase();
        files.retain(|file| file.to_lowercase().contains(&needle));
    }
    if let Some(limit) = query.limit {
        files.truncate(limit.min(5_000));
    }
    Json(WorkspaceFiles { files }).into_response()
}

async fn set_chat_route_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<ModelRouteRequest>,
) -> Response {
    let Some(provider) = crate::llm::types::ProviderId::from_route_name(&request.provider) else {
        return bad_graph_request(format!("unknown provider `{}`", request.provider));
    };
    if !runtime.router().has_provider(provider) {
        return bad_graph_request(format!(
            "provider `{provider}` has no adapter in this runtime"
        ));
    }
    match runtime.llm_registry.set_chat_route(
        &request.provider,
        &request.model,
        request.reasoning_effort,
    ) {
        Ok(()) => {
            let route = runtime
                .llm_registry
                .route_for(crate::llm::types::TaskType::Chat);
            Json(json!({ "ok": true, "route": route })).into_response()
        }
        Err(error) => bad_graph_request(error.to_string()),
    }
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
    let appearance = raw_disk
        .as_ref()
        .and_then(|v| v.get("desktop"))
        .and_then(|v| v.get("appearance"))
        .and_then(|v| v.as_str())
        .filter(|s| matches!(*s, "system" | "light" | "dark"))
        .unwrap_or("system")
        .to_string();
    let workspace_root = raw_disk
        .as_ref()
        .and_then(|v| v.get("workspaceRoot"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| runtime.workspace_root().to_string_lossy().into_owned());
    let llm_cfg = raw_disk
        .as_ref()
        .and_then(|v| crate::runtime::config::load_llm_config(v).ok());
    let chat_route = llm_cfg
        .as_ref()
        .and_then(|cfg| cfg.routing.get(&crate::llm::types::TaskType::Chat).cloned())
        .or_else(|| runtime.llm_registry.route_for(crate::llm::types::TaskType::Chat));

    let providers = super::setup::setup_providers()
        .iter()
        .map(|pid| {
            let id_str = pid.as_route_name();
            let disk_provider = llm_cfg.as_ref().and_then(|cfg| cfg.providers.get(id_str));
            let live = runtime.llm_registry.provider(*pid);
            let base_url = disk_provider
                .and_then(|p| p.base_url.clone())
                .or_else(|| live.as_ref().and_then(|l| l.base_url.clone()));
            let config_key = disk_provider
                .and_then(|p| p.api_key.as_ref().map(|s| s.expose().to_string()))
                .filter(|s| !s.trim().is_empty());
            let enabled = if let Some(ref cfg) = llm_cfg {
                let allowed = cfg
                    .enabled_providers
                    .as_ref()
                    .is_none_or(|allow| allow.contains(pid));
                let denied = cfg.disabled_providers.contains(pid);
                allowed && !denied
            } else {
                live.as_ref().is_some_and(|l| l.enabled)
            };
            let has_api_key =
                config_key.is_some() || live.as_ref().is_some_and(|l| l.is_authenticated());
            let api_key_masked = config_key.as_deref().map(mask_api_key);
            let key_source = if config_key.is_some() {
                crate::llm::registry::KeySource::Config
            } else if let Some(live) = live {
                live.key_source.clone()
            } else {
                crate::llm::registry::KeySource::None
            };
            ProviderSettingsView {
                id: id_str.to_string(),
                label: super::setup::provider_display_name(*pid).to_string(),
                uses_subscription: pid.uses_subscription(),
                default_base_url: super::setup::default_base_url(*pid).to_string(),
                default_model: crate::transport::setup::default_model_for(*pid).to_string(),
                base_url,
                has_api_key,
                api_key_masked,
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

async fn settings_get_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    Json(build_settings_snapshot(&runtime)).into_response()
}

fn first_authenticated_patched_provider(
    llm: &serde_json::Map<String, Value>,
    normalized_providers: &[(
        crate::llm::types::ProviderId,
        crate::daemon::protocol::ProviderSettingsPatch,
    )],
) -> Option<crate::llm::types::ProviderId> {
    let disabled = llm.get("disabled_providers").and_then(Value::as_array);
    let enabled_allow = llm.get("enabled_providers").and_then(Value::as_array);
    let providers = llm.get("providers").and_then(Value::as_object);

    for (pid, _) in normalized_providers {
        let key = pid.as_route_name();
        if disabled.is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(key))) {
            continue;
        }
        if enabled_allow.is_some_and(|arr| !arr.iter().any(|v| v.as_str() == Some(key))) {
            continue;
        }
        let provider_entry = providers.and_then(|map| {
            map.get(key).or_else(|| match pid {
                crate::llm::types::ProviderId::Custom => map.get("openai-responses"),
                crate::llm::types::ProviderId::ZAiAnthropic => map.get("zai_anthropic"),
                _ => None,
            })
        });
        if *pid == crate::llm::types::ProviderId::Custom
            && !provider_entry
                .and_then(|v| v.get("baseUrl"))
                .and_then(Value::as_str)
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
            .and_then(|v| v.get("apiKey"))
            .and_then(Value::as_str)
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
        .and_then(crate::llm::types::ProviderId::from_route_name)
        .map(|pid| pid.as_route_name().to_string())
}

fn route_chain_within_allowed(
    route: &Value,
    allowed: &std::collections::HashSet<String>,
) -> bool {
    let Some(provider) = normalized_route_provider(route) else {
        return false;
    };
    if !allowed.contains(&provider) {
        return false;
    }
    match route.get("fallback") {
        Some(fallback) if !fallback.is_null() => route_chain_within_allowed(fallback, allowed),
        _ => true,
    }
}

fn prune_disallowed_fallback(route: &mut Value, allowed: &std::collections::HashSet<String>) {
    let Some(obj) = route.as_object_mut() else {
        return;
    };
    let should_remove = match obj.get("fallback") {
        Some(fallback) if !fallback.is_null() => !normalized_route_provider(fallback)
            .is_some_and(|provider| allowed.contains(&provider)),
        _ => false,
    };
    if should_remove {
        obj.remove("fallback");
    } else if let Some(fallback) = obj.get_mut("fallback").filter(|v| !v.is_null()) {
        prune_disallowed_fallback(fallback, allowed);
    }
}

fn apply_chat_route_update(
    llm: &mut serde_json::Map<String, Value>,
    has_existing_routes: bool,
    route: &crate::daemon::protocol::ModelRouteRequest,
) -> anyhow::Result<()> {
    let canonical_provider = crate::llm::types::ProviderId::from_route_name(&route.provider)
        .map(|p| p.as_route_name().to_string())
        .unwrap_or_else(|| route.provider.clone());
    let model_id = route.model.trim().to_string();
    let trusted_providers: std::collections::HashSet<String> = llm
        .get("memoryInference")
        .or_else(|| llm.get("memory_inference"))
        .and_then(|mi| {
            mi.get("trustedProviders")
                .or_else(|| mi.get("trusted_providers"))
        })
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(|s| {
                    crate::llm::types::ProviderId::from_route_name(s)
                        .map(|p| p.as_route_name().to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    let routing = llm.entry("routing").or_insert_with(|| json!({}));
    let routing = routing
        .as_object_mut()
        .context("llm.routing must be an object")?;
    let old_chat_provider = routing.get("chat").and_then(normalized_route_provider);

    {
        let chat = routing.entry("chat").or_insert_with(|| json!({}));
        let chat = chat
            .as_object_mut()
            .context("llm.routing.chat must be an object")?;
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
    if let Some(ref prev) = old_chat_provider {
        old_allowed.insert(prev.clone());
    }
    let mut new_allowed = trusted_providers;
    new_allowed.insert(canonical_provider.clone());

    if !has_existing_routes || !routing.contains_key("general") {
        routing.insert(
            "general".into(),
            json!({
                "provider": canonical_provider,
                "model": model_id,
            }),
        );
    }

    for task in ["memory_dream", "memory_lawyer"] {
        if !has_existing_routes || !routing.contains_key(task) {
            routing.insert(
                task.into(),
                json!({
                    "provider": canonical_provider,
                    "model": model_id,
                }),
            );
            continue;
        }
        if old_chat_provider.as_deref() == Some(canonical_provider.as_str()) {
            continue;
        }
        if let Some(existing) = routing.get_mut(task) {
            let was_valid = route_chain_within_allowed(existing, &old_allowed);
            let still_valid = route_chain_within_allowed(existing, &new_allowed);
            if was_valid && !still_valid {
                if normalized_route_provider(existing)
                    .is_some_and(|provider| new_allowed.contains(&provider))
                {
                    prune_disallowed_fallback(existing, &new_allowed);
                } else {
                    *existing = json!({
                        "provider": canonical_provider,
                        "model": model_id,
                    });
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
            return bad_graph_request(format!(
                "appearance must be 'system', 'light', or 'dark', got '{appearance}'"
            ));
        }
    }
    let workspace_changed = match &request.workspace_root {
        Some(Some(root)) => match crate::runtime::config::validate_workspace_root(root) {
            Ok(canonical) => canonical.as_path() != runtime.workspace_root(),
            Err(error) => return bad_graph_request(error.to_string()),
        },
        Some(None) => std::fs::read_to_string(&runtime.paths().config)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| {
                v.get("workspaceRoot")
                    .and_then(|w| w.as_str())
                    .map(|s| !s.trim().is_empty())
            })
            .unwrap_or(false),
        None => false,
    };
    let allowed_providers = super::setup::setup_providers();
    let mut normalized_providers = Vec::new();
    for (raw_id, patch) in &request.providers {
        let Some(pid) = crate::llm::types::ProviderId::from_route_name(raw_id) else {
            return bad_graph_request(format!("unknown provider `{raw_id}`"));
        };
        if !allowed_providers.contains(&pid) {
            return bad_graph_request(format!("provider `{raw_id}` is not compiled in this bundle"));
        }
        normalized_providers.push((pid, patch.clone()));
    }
    normalized_providers.sort_by_key(|(pid, patch)| {
        let supplied_key = patch
            .api_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        (!supplied_key, pid.as_route_name())
    });
    if let Some(ref route) = request.chat_route {
        let Some(pid) = crate::llm::types::ProviderId::from_route_name(&route.provider) else {
            return bad_graph_request(format!("unknown provider `{}`", route.provider));
        };
        if !allowed_providers.contains(&pid) {
            return bad_graph_request(format!(
                "provider `{}` is not compiled in this bundle",
                route.provider
            ));
        }
        if route.model.trim().is_empty() {
            return bad_graph_request("chatRoute.model must not be empty");
        }
    }

    let providers_changed = !normalized_providers.is_empty();

    let persist_result = super::setup::update_config_json(runtime.paths(), true, |root, _| {
        if let Some(ref appearance) = request.appearance {
            let desktop = root.entry("desktop").or_insert_with(|| json!({}));
            let desktop = desktop
                .as_object_mut()
                .context("desktop configuration must be an object")?;
            desktop.insert("appearance".into(), json!(appearance));
        }
        if let Some(ref workspace_root) = request.workspace_root {
            match workspace_root {
                Some(path) => {
                    let canonical = crate::runtime::config::validate_workspace_root(path)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    root.insert(
                        "workspaceRoot".into(),
                        json!(canonical.to_string_lossy().into_owned()),
                    );
                }
                None => {
                    root.remove("workspaceRoot");
                }
            }
        }
        if providers_changed || request.chat_route.is_some() {
            let llm = root.entry("llm").or_insert_with(|| json!({}));
            let llm = llm
                .as_object_mut()
                .context("llm configuration must be an object")?;
            if providers_changed {
                {
                    let providers = llm.entry("providers").or_insert_with(|| json!({}));
                    let providers = providers
                        .as_object_mut()
                        .context("llm.providers must be an object")?;
                    for (pid, patch) in &normalized_providers {
                        let key = pid.as_route_name();
                        let entry = providers.entry(key).or_insert_with(|| json!({}));
                        let entry = entry
                            .as_object_mut()
                            .context("provider entry must be an object")?;
                        if !pid.uses_subscription() {
                            if patch.clear_api_key {
                                entry.remove("apiKey");
                            } else if let Some(ref api_key) = patch.api_key {
                                let trimmed = api_key.trim();
                                if !trimmed.is_empty() {
                                    entry.insert("apiKey".into(), json!(trimmed));
                                }
                            }
                            if let Some(ref base_url) = patch.base_url {
                                match base_url {
                                    Some(url) if !url.trim().is_empty() => {
                                        entry.insert("baseUrl".into(), json!(url.trim()));
                                    }
                                    _ => {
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
                if let Some(pid) =
                    first_authenticated_patched_provider(llm, &normalized_providers)
                {
                    let model_id = crate::transport::setup::default_model_for(pid);
                    let routing = llm.entry("routing").or_insert_with(|| json!({}));
                    let routing = routing
                        .as_object_mut()
                        .context("llm.routing must be an object")?;
                    for task in ["chat", "memory_dream", "memory_lawyer", "general"] {
                        routing.insert(
                            task.into(),
                            json!({
                                "provider": pid.as_route_name(),
                                "model": model_id,
                            }),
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
    if providers_changed || request.chat_route.is_some() {
        if runtime
            .reload_llm_config(request.chat_route.is_none())
            .is_err()
        {
            restart_required = true;
        }
    }

    let settings = build_settings_snapshot(&runtime);
    Json(UpdateSettingsResponse {
        saved: true,
        restart_required,
        settings,
    })
    .into_response()
}

async fn event_stream_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<EventStreamQuery>,
) -> Response {
    if query.scope.as_deref() == Some("work") {
        return work_event_stream(runtime).await;
    }
    if query.scope.as_deref().is_some_and(|scope| scope != "chat") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"unknown event scope"})),
        )
            .into_response();
    }
    let Some(session_id) = query.session_id else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"chat events require sessionId"})),
        )
            .into_response();
    };
    let session = match runtime.try_create_session(&session_id).await {
        Ok(session) => session,
        Err(error) => {
            return internal_error("openEventSession", &error);
        }
    };
    let mut conversation = session.subscribe_conversation();
    let mut presentations = runtime.context.subscribe_presentations();
    let mut tasks = runtime.task_broker.subscribe();
    let mut sub_agents = runtime.sub_agents.subscribe();
    let mut control = runtime.subscribe_control_events();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(128);
    let session_guard = session;
    let owner = runtime.clone();
    runtime
        .spawn_tracked(async move {
            let _session_guard = session_guard;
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
                let payload = tokio::select! {
                    _ = refresh.tick(), if query.harness => {
                        let view = match super::harness::current_session(&owner, _session_guard.session_id()) {
                            Ok(view) => view, Err(error) => {tracing::warn!(%error,"reading session harness projection"); break;}
                        };
                        let token = (view.draft.as_ref().map(|d|d.live_sequence),view.preference.clone(),view.latest.as_ref().map(|v|(v.run_id.clone(),v.cursor)),view.queued_request.as_ref().map(|r|r.sequence));
                        if previous.as_ref() == Some(&token) {continue;}
                        previous = Some(token);
                        DaemonEventPayload::HarnessChanged(view)
                    }
                    _ = tx.closed() => break,
                    event = conversation.recv() => match event {
                        Ok(event) => DaemonEventPayload::Conversation(event),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => DaemonEventPayload::ResyncRequired,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    event = presentations.recv() => match event {
                        Ok(event) if event.session_id()==_session_guard.session_id() => DaemonEventPayload::Conversation(event),
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => DaemonEventPayload::ResyncRequired,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    event = tasks.recv() => match event {
                        Ok(event) => DaemonEventPayload::Task(event),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => DaemonEventPayload::ResyncRequired,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    event = sub_agents.recv() => match event {
                        Ok(event) => DaemonEventPayload::SubAgent(event),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => DaemonEventPayload::ResyncRequired,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    event = control.recv() => match event {
                        Ok(payload) => payload,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => DaemonEventPayload::ResyncRequired,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                };
                sequence = sequence.saturating_add(1);
                let event = presentation::runtime_event(sequence, payload);
                let Ok(data) = serde_json::to_string(&event) else {
                    continue;
                };
                if tx.send(Ok(Event::default().event("runtime").data(data))).await.is_err() {
                    break;
                }
            }
        })
        .await;
    Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx)).into_response()
}

async fn work_event_stream(runtime: Arc<Runtime>) -> Response {
    let work = match runtime.work() {
        Ok(work) => work.clone(),
        Err(error) => return super::work::failure(error),
    };
    // Subscribe before the first durable position. The watch is coalesced;
    // durable Changes, not stream sequence, is the recovery authority.
    let mut changed = work.subscribe_changes();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(8);
    runtime
        .spawn_tracked(async move {
            let mut previous = None;
            let mut sequence = 0_u64;
            let mut repair = tokio::time::interval(std::time::Duration::from_secs(5));
            repair.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let initial = DaemonEvent {
                sequence,
                payload: DaemonEventPayload::ResyncRequired,
            };
            if tx
                .send(Ok(Event::default()
                    .event("runtime")
                    .data(serde_json::to_string(&initial).unwrap_or_default())))
                .await
                .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    _ = tx.closed() => return,
                    change = changed.changed() => if change.is_err() { return; },
                    _ = repair.tick() => {}
                }
                let owner = work.clone();
                let position = work
                    .blocking(move || owner.sync().map_err(Into::into))
                    .await;
                let payload = match position {
                    Ok(sync) if previous.as_ref() == Some(&sync) => continue,
                    Ok(sync) => {
                        previous = Some(sync.clone());
                        DaemonEventPayload::WorkChanged(sync)
                    }
                    Err(_) => {
                        previous = None;
                        DaemonEventPayload::ResyncRequired
                    }
                };
                sequence = sequence.saturating_add(1);
                let event = DaemonEvent { sequence, payload };
                if tx
                    .send(Ok(Event::default()
                        .event("runtime")
                        .data(serde_json::to_string(&event).unwrap_or_default())))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        })
        .await;
    Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx)).into_response()
}

async fn health_handler(State(runtime): State<Arc<Runtime>>) -> Json<Value> {
    let mcp_statuses = match runtime.mcp_manager() {
        Ok(manager) => manager.get_statuses().await,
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
        .map(|grant| grant.feature.as_str())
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
        "sessions": {
            "total": session_count + 1, // +1 for default session
            "named": session_count,
        },
        "turns": {
            "active": metrics.active_turns,
            "processed": metrics.turns_processed,
        },
        "mcp": mcp,
    }))
}

async fn metrics_handler(State(runtime): State<Arc<Runtime>>) -> Json<Value> {
    let snapshot = runtime.metrics.snapshot();
    Json(
        serde_json::to_value(&snapshot)
            .unwrap_or_else(|_| json!({ "error": "serialization failed" })),
    )
}

async fn reload_handler(State(runtime): State<Arc<Runtime>>) -> axum::response::Response {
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
    body: axum::body::Bytes,
) -> Response {
    let request: ChatNewRequest = if body.is_empty() {
        ChatNewRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => return bad_graph_request(format!("invalid session request: {error}")),
        }
    };
    if let Some(pid) = request
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        match runtime.store.get_project(pid).await {
            Ok(Some(_)) => {}
            Ok(None) => return bad_graph_request(format!("unknown project `{pid}`")),
            Err(error) => return internal_error("loadProjectForSession", &error),
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(error) = runtime.try_create_session(&id).await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "code": "session_capacity",
                "error": sanitize_error(&error),
            })),
        )
            .into_response();
    }
    let summary = match runtime
        .store
        .create_session_metadata(&id, "chat", request.title, request.project_id)
        .await
    {
        Ok(summary) => summary,
        Err(error) => return bad_graph_request(error.to_string()),
    };
    broadcast_sessions(&runtime).await;
    Json(json!({ "ok": true, "sessionId": id, "session": summary })).into_response()
}

async fn memory_search_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<MemorySearchQuery>,
) -> Json<Value> {
    let limit = memory_recall_limit(query.limit);
    let response = match runtime.runtime_memory() {
        Ok(memory) => {
            memory
                .execute(RuntimeMemoryCommand::Recall {
                    query: query.q.clone(),
                    limit,
                })
                .await
        }
        Err(error) => Err(error),
    };
    match response {
        Ok(MemoryResponse::Recall { batch }) => Json(json!({
            "query": query.q,
            "caseId": batch.case_id,
            "caseRevision": batch.case_revision,
            "results": batch
                .citations
                .iter()
                .map(memory_search_result_json)
                .collect::<Vec<_>>(),
        })),
        Ok(_) => Json(json!({
            "query": query.q,
            "results": [],
            "error": "native memory returned an unexpected response",
        })),
        Err(error) => {
            tracing::error!("/memory/search failed: {error}");
            Json(json!({
                "query": query.q,
                "results": [],
                "error": sanitize_error(&error),
            }))
        }
    }
}

fn memory_recall_limit(requested: Option<usize>) -> usize {
    requested.unwrap_or(10).clamp(1, 25)
}

fn memory_search_result_json(citation: &MemoryCitation) -> Value {
    json!({
        "id": record_ref_label(citation.record),
        "record": citation.record,
        "revision": citation.revision,
        "text": citation.text,
        "scope": citation.scope,
        "temporal": citation.temporal,
        "evidenceIds": citation.evidence_ids,
        "evidence": citation.evidence,
        "exactMatch": citation.exact_match,
        "matchedTermCount": citation.matched_term_count,
    })
}

async fn memory_retract_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
    Json(request): Json<MemoryRetractRequest>,
) -> Response {
    if id.trim().is_empty() || id.len() > MAX_GRAPH_ID_BYTES {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "invalid memory id"})),
        )
            .into_response();
    }
    let record = match parse_record_ref(&id) {
        Ok(record) => record,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": error.to_string()})),
            )
                .into_response();
        }
    };
    if request.expected_revision == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "expectedRevision must be positive"})),
        )
            .into_response();
    }
    match runtime
        .execute_operator_memory(OperatorMemoryCommand::Retract {
            record,
            expected_revision: request.expected_revision,
        })
        .await
    {
        Ok(MemoryResponse::Retraction { record, revision }) => Json(json!({
            "ok": true,
            "record": record,
            "id": record_ref_label(record),
            "revision": revision,
            "operation": "retract",
            "retention": "immutable evidence and audit history retained",
        }))
        .into_response(),
        Ok(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "unexpected native memory response"})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": sanitize_error(&error)})),
        )
            .into_response(),
    }
}

async fn memory_operator_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(wire): Json<MemoryOperatorRequestV1>,
) -> Response {
    let request_id = wire.request_id.clone();
    let (_, command) = match wire.into_application() {
        Ok(decoded) => decoded,
        Err(error) => {
            return memory_wire_error(StatusCode::BAD_REQUEST, request_id, &error);
        }
    };
    match runtime.execute_operator_memory(command).await {
        Ok(response) => match MemoryOperatorResponseV1::success(request_id.clone(), &response) {
            Ok(response) => Json(response).into_response(),
            Err(error) => memory_wire_error(StatusCode::INTERNAL_SERVER_ERROR, request_id, &error),
        },
        Err(error) => memory_wire_error(StatusCode::CONFLICT, request_id, &error),
    }
}

async fn artifact_snapshot_upload_handler(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let request_id = match required_header(&headers, MEMORY_REQUEST_ID_HEADER) {
        Ok(value) => {
            if let Err(error) = validate_request_id(&value) {
                return memory_wire_error(
                    StatusCode::BAD_REQUEST,
                    "invalid-request".to_string(),
                    &error,
                );
            }
            value
        }
        Err(error) => {
            return memory_wire_error(
                StatusCode::BAD_REQUEST,
                "invalid-request".to_string(),
                &error,
            );
        }
    };
    let parsed = (|| -> anyhow::Result<_> {
        anyhow::ensure!(
            required_header(&headers, MEMORY_API_VERSION_HEADER)? == MEMORY_OPERATOR_API_VERSION,
            "unsupported memory upload API version"
        );
        let operation_id = OperationId(parse_header_ulid(&headers, MEMORY_OPERATION_ID_HEADER)?);
        let collection_id =
            match parse_record_ref(&required_header(&headers, MEMORY_COLLECTION_ID_HEADER)?)? {
                mmdb::native_memory::RecordRef::ArtifactCollection(id) => id,
                _ => anyhow::bail!("collection header must identify an artifact collection"),
            };
        let expected_collection_revision =
            required_header(&headers, MEMORY_EXPECTED_REVISION_HEADER)?
                .parse::<u64>()
                .context("invalid expected collection revision")?;
        let observed_at_ms = required_header(&headers, MEMORY_OBSERVED_AT_HEADER)?
            .parse::<i64>()
            .context("invalid observed-at timestamp")?;
        let media_type = required_header(&headers, header::CONTENT_TYPE.as_str())?;
        Ok((
            operation_id,
            collection_id,
            expected_collection_revision,
            observed_at_ms,
            media_type,
        ))
    })();
    let (operation_id, collection_id, expected_collection_revision, observed_at_ms, media_type) =
        match parsed {
            Ok(value) => value,
            Err(error) => return memory_wire_error(StatusCode::BAD_REQUEST, request_id, &error),
        };

    let bytes = match collect_bounded_body(body, MAX_ARTIFACT_UPLOAD_BYTES).await {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => {
            return memory_wire_error(
                StatusCode::BAD_REQUEST,
                request_id,
                &anyhow::anyhow!("artifact snapshot body must not be empty"),
            );
        }
        Err(error) => {
            return memory_wire_error(StatusCode::PAYLOAD_TOO_LARGE, request_id, &error);
        }
    };
    let response = runtime
        .execute_operator_memory(OperatorMemoryCommand::ImportArtifactSnapshot {
            operation_id,
            collection_id,
            expected_collection_revision,
            observed_at_ms,
            media_type,
            bytes,
        })
        .await;
    match response {
        Ok(response) => match MemoryOperatorResponseV1::success(request_id.clone(), &response) {
            Ok(response) => Json(response).into_response(),
            Err(error) => memory_wire_error(StatusCode::INTERNAL_SERVER_ERROR, request_id, &error),
        },
        Err(error) => memory_wire_error(StatusCode::CONFLICT, request_id, &error),
    }
}

async fn artifact_snapshot_download_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(snapshot_id): Path<String>,
) -> Response {
    let snapshot_id = match parse_record_ref(&format!("artifact-snapshot:{snapshot_id}")) {
        Ok(mmdb::native_memory::RecordRef::ArtifactSnapshot(id)) => id,
        _ => return (StatusCode::BAD_REQUEST, "invalid artifact snapshot id").into_response(),
    };
    match runtime
        .execute_operator_memory(OperatorMemoryCommand::MaterializeArtifactSnapshot { snapshot_id })
        .await
    {
        Ok(MemoryResponse::ArtifactSnapshotMaterialized { blob: Some(blob) }) => {
            let byte_len = blob.bytes.len().to_string();
            let mut response = Response::new(Body::from(blob.bytes));
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            if insert_header(headers, header::CONTENT_TYPE.as_str(), &blob.media_type).is_err()
                || insert_header(
                    headers,
                    MEMORY_CONTENT_DIGEST_HEADER,
                    &digest_hex(&blob.content_digest),
                )
                .is_err()
                || insert_header(
                    headers,
                    MEMORY_API_VERSION_HEADER,
                    MEMORY_OPERATOR_API_VERSION,
                )
                .is_err()
                || insert_header(headers, header::CONTENT_LENGTH.as_str(), &byte_len).is_err()
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "artifact metadata is not HTTP-safe",
                )
                    .into_response();
            }
            response
        }
        Ok(MemoryResponse::ArtifactSnapshotMaterialized { blob: None }) => (
            StatusCode::NOT_FOUND,
            "artifact snapshot payload unavailable",
        )
            .into_response(),
        Ok(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected native memory response",
        )
            .into_response(),
        Err(error) => (StatusCode::CONFLICT, sanitize_error(&error)).into_response(),
    }
}

async fn evidence_source_download_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(evidence_id): Path<String>,
) -> Response {
    let evidence_id = match parse_record_ref(&format!("evidence:{evidence_id}")) {
        Ok(mmdb::native_memory::RecordRef::Evidence(id)) => id,
        _ => return (StatusCode::BAD_REQUEST, "invalid evidence id").into_response(),
    };
    match runtime
        .execute_operator_memory(OperatorMemoryCommand::ResolveEvidenceSource { evidence_id })
        .await
    {
        Ok(MemoryResponse::EvidenceSourceResolved { pin, bytes }) => {
            if bytes.len() as u64 != pin.byte_len {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "resolved source length does not match its canonical pin",
                )
                    .into_response();
            }
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            let content_digest = digest_hex(&pin.content_digest);
            let state_revision = pin.observed_state_revision.to_string();
            let byte_len = pin.byte_len.to_string();
            let metadata = [
                (header::CONTENT_TYPE.as_str(), "application/octet-stream"),
                (MEMORY_CONTENT_DIGEST_HEADER, content_digest.as_str()),
                (MEMORY_SOURCE_SESSION_HEADER, pin.session_id.as_str()),
                (MEMORY_SOURCE_RUN_HEADER, pin.run_id.as_str()),
                (MEMORY_SOURCE_STATE_REVISION_HEADER, state_revision.as_str()),
                (MEMORY_API_VERSION_HEADER, MEMORY_OPERATOR_API_VERSION),
                (header::CONTENT_LENGTH.as_str(), byte_len.as_str()),
            ];
            if metadata
                .iter()
                .any(|(name, value)| insert_header(headers, name, value).is_err())
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "source metadata is not HTTP-safe",
                )
                    .into_response();
            }
            response
        }
        Ok(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected native memory response",
        )
            .into_response(),
        Err(error) => (StatusCode::CONFLICT, sanitize_error(&error)).into_response(),
    }
}

async fn collect_bounded_body(body: Body, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("cannot read artifact upload body")?;
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= limit,
            "artifact upload exceeds {limit} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn memory_wire_error(
    status: StatusCode,
    request_id: String,
    error: &impl std::fmt::Display,
) -> Response {
    (
        status,
        Json(MemoryOperatorResponseV1::failure(
            request_id,
            sanitize_error(error),
        )),
    )
        .into_response()
}

fn required_header(headers: &HeaderMap, name: &str) -> anyhow::Result<String> {
    let value = headers
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("missing required header `{name}`"))?
        .to_str()
        .with_context(|| format!("header `{name}` is not valid ASCII"))?;
    anyhow::ensure!(
        !value.is_empty() && value.len() <= 512,
        "invalid header `{name}`"
    );
    Ok(value.to_string())
}

fn parse_header_ulid(headers: &HeaderMap, name: &str) -> anyhow::Result<ulid::Ulid> {
    required_header(headers, name)?
        .parse()
        .with_context(|| format!("header `{name}` is not a ULID"))
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> anyhow::Result<()> {
    let name = axum::http::HeaderName::from_bytes(name.as_bytes())?;
    let value = HeaderValue::from_str(value)?;
    headers.insert(name, value);
    Ok(())
}

async fn workflows_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    match runtime.workflow_runner() {
        Ok(runner) => Json(json!({
            "workflows": runner.definitions(),
            "rhaiScripts": runner.rhai_scripts(),
            "diagnostics": runner.diagnostics(),
        }))
        .into_response(),
        Err(error) => feature_unavailable(&error),
    }
}

async fn rhai_run_handler(
    Path(name): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> axum::response::Response {
    let runner = match runtime.workflow_runner() {
        Ok(runner) => runner,
        Err(error) => return feature_unavailable(&error),
    };
    match runner.run_rhai(&name).await {
        Ok(output) => Json(json!({ "ok": true, "output": output })).into_response(),
        Err(error) => {
            tracing::error!("/rhai/{name}/run failed: {error}");
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": sanitize_error(&error) })),
            )
                .into_response()
        }
    }
}

async fn workflow_run_handler(
    Path(id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> axum::response::Response {
    let runner = match runtime.workflow_runner() {
        Ok(runner) => runner,
        Err(error) => return feature_unavailable(&error),
    };
    match runner.run_once(&id).await {
        Ok(mut run) => {
            if let Some(err) = run.error.take() {
                run.error = Some(sanitize_error_str(&err));
            }
            Json(json!({ "ok": true, "run": run })).into_response()
        }
        Err(error) => {
            tracing::error!("/workflows/{id}/run failed: {error}");
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": sanitize_error(&error) })),
            )
                .into_response()
        }
    }
}

async fn workflow_runs_handler(
    Path(id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<RunsQuery>,
) -> axum::response::Response {
    let runner = match runtime.workflow_runner() {
        Ok(runner) => runner,
        Err(error) => return feature_unavailable(&error),
    };
    match runner.list_runs(&id, query.limit.unwrap_or(20)).await {
        Ok(runs) => {
            let sanitized_runs: Vec<Value> = runs
                .into_iter()
                .map(|mut r| {
                    if let Some(err) = r.error.take() {
                        r.error = Some(sanitize_error_str(&err));
                    }
                    serde_json::to_value(&r).unwrap_or(Value::Null)
                })
                .collect();
            Json(json!({ "workflowId": id, "runs": sanitized_runs })).into_response()
        }
        Err(error) => {
            tracing::error!("/workflows/{id}/runs failed: {error}");
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": sanitize_error(&error) })),
            )
                .into_response()
        }
    }
}

async fn context_read_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<crate::runtime::context::ContextReadRequest>,
) -> Response {
    match runtime.context.read_context(request).await {
        Ok(value) => {
            Json(crate::daemon::protocol::ContextReadResponse { ok: true, value }).into_response()
        }
        Err(error) => graph_operation_error("readContext", &error),
    }
}

async fn context_text_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<crate::daemon::protocol::ContextTextRequest>,
) -> Response {
    match runtime
        .context
        .read_source_text(
            &request.session,
            request.sequence,
            request.offset,
            request.limit,
        )
        .await
    {
        Ok(page) => Json(crate::daemon::protocol::ContextTextResponse {
            text: page.text,
            offset: page.offset,
            next_offset: page.next_offset,
            total_bytes: page.total_bytes,
        })
        .into_response(),
        Err(error) => graph_operation_error("readContextText", &error),
    }
}

async fn context_bind_action_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(binding): Json<crate::runtime::context::ActionBinding>,
) -> Response {
    match runtime
        .context
        .bind_action(
            &runtime.tool_registry,
            crate::features::FeatureScopeId::GLOBAL,
            runtime.feature_snapshot(),
            binding,
        )
        .await
    {
        Ok(name) => {
            match runtime.tool_contracts().await {
                Ok(contracts) => {
                    if let Some(graph) = runtime.graph_engine_if_available() {
                        graph.set_tool_contracts(contracts).await;
                    }
                }
                Err(error) => return graph_operation_error("refreshActionContracts", &error),
            }
            Json(json!({"ok":true,"tool":name})).into_response()
        }
        Err(error) => graph_operation_error("bindAction", &error),
    }
}

async fn graph_constraints_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(run_id): Path<String>,
    Json(body): Json<crate::daemon::protocol::GraphConstraintsRequest>,
) -> Response {
    match require_graph!(runtime)
        .update_constraints(&run_id, body.expected_revision, body.constraints)
        .await
    {
        Ok(run) => Json(crate::daemon::protocol::GraphConstraintsResponse { ok: true, run })
            .into_response(),
        Err(error) => graph_operation_error("updateConstraints", &error),
    }
}

async fn graph_dynamic_run_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<DynamicGraphRunRequest>,
) -> Response {
    if let Err(error) = validate_identifier("threadId", &body.thread_id)
        .and_then(|_| validate_text("goal", &body.goal, MAX_GRAPH_GOAL_BYTES))
        .and_then(|_| validate_json_object("inputs", &body.inputs))
        .and_then(|_| validate_json_size("inputs", &body.inputs, MAX_GRAPH_INPUT_BYTES))
    {
        return bad_graph_request(error);
    }

    let graph = require_graph!(runtime);
    match graph
        .plan_and_run(body.thread_id, body.goal, body.inputs)
        .await
    {
        Ok(run) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "run": public_json(&run) })),
        )
            .into_response(),
        Err(error) => graph_operation_error("dynamicPlanAndRun", &error),
    }
}

async fn graph_runs_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<GraphRunsQuery>,
) -> Response {
    let limit = match bounded_limit(
        "limit",
        query.limit,
        DEFAULT_GRAPH_LIST_LIMIT,
        MAX_GRAPH_LIST_LIMIT,
    ) {
        Ok(limit) => limit,
        Err(error) => return bad_graph_request(error),
    };
    let graph = require_graph!(runtime);
    match graph.store().list_runs(limit) {
        Ok(runs) => {
            let runs = runs.iter().map(graph_run_summary_json).collect::<Vec<_>>();
            Json(json!({ "runs": runs, "limit": limit })).into_response()
        }
        Err(error) => graph_internal_error("listRuns", &error),
    }
}

async fn graph_run_detail_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<GraphRunDetailQuery>,
) -> Response {
    if let Err(error) = validate_identifier("runId", &run_id) {
        return bad_graph_request(error);
    }
    let event_limit = match bounded_limit(
        "eventsLimit",
        query.events_limit,
        DEFAULT_GRAPH_EVENT_LIMIT,
        MAX_GRAPH_EVENT_LIMIT,
    ) {
        Ok(limit) => limit,
        Err(error) => return bad_graph_request(error),
    };
    let node_limit = match bounded_limit(
        "nodeExecutionsLimit",
        query.node_executions_limit,
        DEFAULT_GRAPH_RECORD_LIMIT,
        MAX_GRAPH_RECORD_LIMIT,
    ) {
        Ok(limit) => limit,
        Err(error) => return bad_graph_request(error),
    };
    let effect_limit = match bounded_limit(
        "effectsLimit",
        query.effects_limit,
        DEFAULT_GRAPH_RECORD_LIMIT,
        MAX_GRAPH_RECORD_LIMIT,
    ) {
        Ok(limit) => limit,
        Err(error) => return bad_graph_request(error),
    };
    let graph = require_graph!(runtime);
    let store = graph.store();
    let run = match store.get_run(&run_id) {
        Ok(Some(run)) => run,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "ok": false, "error": "unknown graph run" })),
            )
                .into_response()
        }
        Err(error) => return graph_internal_error("getRun", &error),
    };
    let plan = match store.get_plan(&run_id, run.value.active_plan_revision) {
        Ok(Some(plan)) => plan,
        Ok(None) => {
            return graph_internal_error(
                "getActivePlan",
                &anyhow::anyhow!("active plan record is missing"),
            )
        }
        Err(error) => return graph_internal_error("getActivePlan", &error),
    };
    let mut nodes = match store.list_node_executions(&run_id) {
        Ok(nodes) => nodes,
        Err(error) => return graph_internal_error("listNodeExecutions", &error),
    };
    let nodes_truncated = nodes.len() > node_limit;
    if nodes_truncated {
        let drop_count = nodes.len().saturating_sub(node_limit);
        nodes.drain(..drop_count);
    }

    let mut events =
        match store.list_events(&run_id, query.after_event, event_limit.saturating_add(1)) {
            Ok(events) => events,
            Err(error) => return graph_internal_error("listEvents", &error),
        };
    let has_more_events = events.len() > event_limit;
    events.truncate(event_limit);
    let next_event_cursor = events.last().map(|event| event.value.sequence);

    let mut effects = match store.list_effects(&run_id) {
        Ok(effects) => effects,
        Err(error) => return graph_internal_error("listEffects", &error),
    };
    let effects_truncated = effects.len() > effect_limit;
    if effects_truncated {
        let drop_count = effects.len().saturating_sub(effect_limit);
        effects.drain(..drop_count);
    }
    let consistent = match store.get_run(&run_id) {
        Ok(Some(latest)) => latest.revision == run.revision,
        Ok(None) => false,
        Err(error) => return graph_internal_error("verifyRunSnapshot", &error),
    };

    Json(json!({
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
    .into_response()
}

async fn graph_cancel_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> Response {
    if let Err(error) = validate_identifier("runId", &run_id) {
        return bad_graph_request(error);
    }
    match runtime.cancel_graph_operator_run(run_id).await {
        Ok(run) => Json(json!({ "ok": true, "run": public_json(&run) })).into_response(),
        Err(error) => graph_operation_error("cancelRun", &error),
    }
}

async fn graph_suspend_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<ManualSuspendRequest>,
) -> Response {
    if let Err(error) = validate_identifier("runId", &run_id)
        .and_then(|_| validate_json_size("reason", &body.reason, MAX_GRAPH_OPERATOR_PAYLOAD_BYTES))
    {
        return bad_graph_request(error);
    }
    match runtime
        .suspend_graph_operator_run(run_id, body.reason)
        .await
    {
        Ok(run) => Json(json!({ "ok": true, "run": public_json(&run) })).into_response(),
        Err(error) => graph_operation_error("suspendRun", &error),
    }
}

async fn graph_resume_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> Response {
    if let Err(error) = validate_identifier("runId", &run_id) {
        return bad_graph_request(error);
    }
    match runtime.resume_graph_operator_run(run_id).await {
        Ok(run) => Json(json!({ "ok": true, "run": public_json(&run) })).into_response(),
        Err(error) => graph_operation_error("resumeRun", &error),
    }
}

async fn graph_approval_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<ApprovalResolutionRequest>,
) -> Response {
    if let Err(error) = validate_identifier("runId", &run_id).and_then(|_| {
        validate_json_size(
            "approval payload",
            &body.payload,
            MAX_GRAPH_OPERATOR_PAYLOAD_BYTES,
        )
    }) {
        return bad_graph_request(error);
    }
    match runtime
        .resolve_graph_approval_operator_run(run_id, body.approved, body.payload)
        .await
    {
        Ok(run) => Json(json!({ "ok": true, "run": public_json(&run) })).into_response(),
        Err(error) => graph_operation_error("resolveApproval", &error),
    }
}

async fn graph_effect_handler(
    Path(run_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<EffectResolutionRequest>,
) -> Response {
    if let Err(error) = validate_identifier("runId", &run_id) {
        return bad_graph_request(error);
    }
    let resolution = if body.committed {
        if body.retry.is_some() {
            return bad_graph_request("retry is only valid when committed is false");
        }
        if !body.output.present {
            return bad_graph_request("output is required when committed is true");
        }
        if let Err(error) = validate_json_size(
            "output",
            &body.output.value,
            MAX_GRAPH_OPERATOR_PAYLOAD_BYTES,
        ) {
            return bad_graph_request(error);
        }
        if let Some(receipt) = body.external_receipt_id.as_deref() {
            if let Err(error) = validate_identifier("externalReceiptId", receipt) {
                return bad_graph_request(error);
            }
        }
        EffectResolution::Committed {
            output: body.output.value,
            external_receipt_id: body.external_receipt_id,
        }
    } else {
        if body.output.present || body.external_receipt_id.is_some() {
            return bad_graph_request(
                "output and externalReceiptId are only valid when committed is true",
            );
        }
        EffectResolution::NotCommitted {
            retry: body.retry.unwrap_or(false),
        }
    };
    match runtime
        .resolve_graph_effect_operator_run(run_id, resolution)
        .await
    {
        Ok(run) => Json(json!({ "ok": true, "run": public_json(&run) })).into_response(),
        Err(error) => graph_operation_error("resolveEffect", &error),
    }
}

async fn graph_candidates_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<CandidateListQuery>,
) -> Response {
    let limit = match bounded_limit(
        "limit",
        query.limit,
        DEFAULT_GRAPH_LIST_LIMIT,
        MAX_GRAPH_LIST_LIMIT,
    ) {
        Ok(limit) => limit,
        Err(error) => return bad_graph_request(error),
    };
    let graph = require_graph!(runtime);
    match graph.store().list_candidates(limit) {
        Ok(candidates) => Json(json!({
            "candidates": candidates.iter().map(candidate_summary_json).collect::<Vec<_>>(),
            "limit": limit,
        }))
        .into_response(),
        Err(error) => graph_internal_error("listCandidates", &error),
    }
}

async fn graph_candidate_handler(
    Path(candidate_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> Response {
    if let Err(error) = validate_identifier("candidateId", &candidate_id) {
        return bad_graph_request(error);
    }
    let graph = require_graph!(runtime);
    match graph.store().get_candidate(&candidate_id) {
        Ok(Some(candidate)) => {
            Json(json!({ "candidate": stored_public_json(&candidate) })).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown template candidate" })),
        )
            .into_response(),
        Err(error) => graph_internal_error("getCandidate", &error),
    }
}

async fn graph_candidate_draft_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<CandidateDraftBody>,
) -> Response {
    if let Some(candidate_id) = body.candidate_id.as_deref() {
        if let Err(error) = validate_identifier("candidateId", candidate_id) {
            return bad_graph_request(error);
        }
    }
    if let Err(error) = validate_identifier("originRunId", &body.origin_run_id)
        .and_then(|_| validate_text("intent", &body.intent, MAX_GRAPH_INTENT_BYTES))
    {
        return bad_graph_request(error);
    }
    if body.parameterizations.len() > MAX_GRAPH_COLLECTION_ITEMS
        || body.tool_schema_hashes.len() > MAX_GRAPH_COLLECTION_ITEMS
    {
        return bad_graph_request(format!(
            "candidate collections must not exceed {MAX_GRAPH_COLLECTION_ITEMS} items"
        ));
    }
    for parameter in &body.parameterizations {
        if let Err(error) = validate_identifier("parameterization nodeId", &parameter.node_id)
            .and_then(|_| {
                validate_text(
                    "parameterization targetPointer",
                    &parameter.target_pointer,
                    4 * 1024,
                )
            })
            .and_then(|_| {
                validate_text(
                    "parameterization inputPointer",
                    &parameter.input_pointer,
                    4 * 1024,
                )
            })
        {
            return bad_graph_request(error);
        }
        if let Some(schema) = parameter.schema.as_ref() {
            if let Err(error) =
                validate_json_size("parameterization schema", schema, MAX_GRAPH_SCHEMA_BYTES)
            {
                return bad_graph_request(error);
            }
        }
    }
    for (label, schema) in [
        ("inputSchema", body.input_schema.as_ref()),
        ("stateSchema", body.state_schema.as_ref()),
        ("outputSchema", body.output_schema.as_ref()),
    ] {
        if let Some(schema) = schema {
            if let Err(error) = validate_json_size(label, schema, MAX_GRAPH_SCHEMA_BYTES) {
                return bad_graph_request(error);
            }
        }
    }
    for (tool_name, schema_hash) in &body.tool_schema_hashes {
        if let Err(error) = validate_identifier("tool name", tool_name)
            .and_then(|_| validate_identifier("tool schema hash", schema_hash))
        {
            return bad_graph_request(error);
        }
    }

    let mut request = DraftCandidateRequest::new(
        body.candidate_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        body.origin_run_id,
        body.intent,
        current_timestamp(),
    );
    request.parameterizations = body
        .parameterizations
        .into_iter()
        .map(|parameter| InputParameterization {
            node_id: parameter.node_id,
            target_pointer: parameter.target_pointer,
            input_pointer: parameter.input_pointer,
            schema: parameter.schema,
            required: parameter.required,
        })
        .collect();
    if let Some(schema) = body.input_schema {
        request.input_schema = schema;
    }
    if let Some(schema) = body.state_schema {
        request.state_schema = schema;
    }
    if let Some(schema) = body.output_schema {
        request.output_schema = schema;
    }
    request.tool_schema_hashes = body.tool_schema_hashes;

    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    match manager.create_draft_from_successful_run(request) {
        Ok(candidate) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "candidate": stored_public_json(&candidate),
                "promoted": false,
                "activated": false,
            })),
        )
            .into_response(),
        Err(error) => graph_operation_error("createCandidateDraft", &error),
    }
}

async fn graph_candidate_validate_handler(
    Path(candidate_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<CandidateValidationBody>,
) -> Response {
    if let Err(error) = validate_identifier("candidateId", &candidate_id) {
        return bad_graph_request(error);
    }
    if body.tested_run_ids.len() > MAX_GRAPH_COLLECTION_ITEMS {
        return bad_graph_request(format!(
            "testedRunIds must not exceed {MAX_GRAPH_COLLECTION_ITEMS} items"
        ));
    }
    for run_id in &body.tested_run_ids {
        if let Err(error) = validate_identifier("tested runId", run_id) {
            return bad_graph_request(error);
        }
    }
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    match manager.validate_candidate(
        &candidate_id,
        body.expected_revision,
        body.tested_run_ids,
        current_timestamp(),
    ) {
        Ok(candidate) => Json(json!({
            "ok": true,
            "candidate": stored_public_json(&candidate),
            "promoted": false,
            "activated": false,
        }))
        .into_response(),
        Err(error) => graph_operation_error("validateCandidate", &error),
    }
}

async fn graph_candidate_test_run_handler(
    Path(candidate_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<CandidateTestRunBody>,
) -> Response {
    if let Err(error) = validate_identifier("candidateId", &candidate_id)
        .and_then(|_| validate_identifier("threadId", &body.thread_id))
        .and_then(|_| validate_json_object("inputs", &body.inputs))
        .and_then(|_| validate_json_size("inputs", &body.inputs, MAX_GRAPH_INPUT_BYTES))
    {
        return bad_graph_request(error);
    }
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    let prepared = match manager.prepare_candidate_test_run(&candidate_id, &body.inputs) {
        Ok(prepared) => prepared,
        Err(error) => return graph_operation_error("prepareCandidateTestRun", &error),
    };
    let mut request = GraphRunRequest::new(body.thread_id, prepared.graph, body.inputs);
    request.candidate_test = Some(prepared.provenance);
    match graph.run(request).await {
        Ok(run) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "candidateId": candidate_id,
                "validationEvidenceRunId": run.run_id,
                "run": public_json(&run),
                "promoted": false,
                "activated": false,
            })),
        )
            .into_response(),
        Err(error) => graph_operation_error("runCandidateTest", &error),
    }
}

async fn graph_candidate_promote_handler(
    Path(candidate_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<CandidatePromotionBody>,
) -> Response {
    if let Err(error) = validate_identifier("candidateId", &candidate_id)
        .and_then(|_| validate_identifier("templateId", &body.template_id))
        .and_then(|_| validate_text("name", &body.name, MAX_GRAPH_ID_BYTES))
    {
        return bad_graph_request(error);
    }
    if body.description.len() > MAX_GRAPH_DESCRIPTION_BYTES {
        return bad_graph_request(format!(
            "description is {} bytes; maximum is {MAX_GRAPH_DESCRIPTION_BYTES}",
            body.description.len()
        ));
    }
    let graph = require_graph!(runtime);
    let already_published = match graph.store().list_template_versions(&body.template_id) {
        Ok(versions) => versions
            .iter()
            .any(|version| version.value.origin_candidate_id == candidate_id),
        Err(error) => return graph_internal_error("inspectCandidatePromotion", &error),
    };
    let manager = TemplateManager::new(graph.store().clone());
    match manager.promote_candidate(PromotionRequest {
        candidate_id,
        expected_candidate_revision: body.expected_revision,
        template_id: body.template_id,
        name: body.name,
        description: body.description,
        now_ts: current_timestamp(),
    }) {
        Ok(result) => (
            if already_published {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            },
            Json(json!({
                "ok": true,
                "templateVersion": stored_public_json(&result.version),
                "candidate": stored_public_json(&result.candidate),
                "activated": false,
            })),
        )
            .into_response(),
        Err(error) => graph_operation_error("promoteCandidate", &error),
    }
}

async fn graph_templates_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<TemplateListQuery>,
) -> Response {
    let limit = match bounded_limit(
        "limit",
        query.limit,
        DEFAULT_GRAPH_LIST_LIMIT,
        MAX_GRAPH_LIST_LIMIT,
    ) {
        Ok(limit) => limit,
        Err(error) => return bad_graph_request(error),
    };
    let graph = require_graph!(runtime);
    let store = graph.store();
    let mut versions =
        match store.list_all_template_versions(MAX_GRAPH_RECORD_LIMIT.saturating_add(1)) {
            Ok(versions) => versions,
            Err(error) => return graph_internal_error("listAllTemplateVersions", &error),
        };
    let version_scan_truncated = versions.len() > MAX_GRAPH_RECORD_LIMIT;
    versions.truncate(MAX_GRAPH_RECORD_LIMIT);
    let aliases = match store.list_aliases() {
        Ok(aliases) => aliases,
        Err(error) => return graph_internal_error("listTemplateAliases", &error),
    };
    let aliases = aliases
        .into_iter()
        .map(|alias| (alias.value.template_id.clone(), alias))
        .collect::<BTreeMap<_, _>>();
    let mut grouped = BTreeMap::<String, (usize, Stored<WorkflowTemplateVersion>)>::new();
    for version in versions {
        let template_id = version.value.template_id.clone();
        grouped
            .entry(template_id)
            .and_modify(|entry| {
                entry.0 += 1;
                if version.value.version > entry.1.value.version {
                    entry.1 = version.clone();
                }
            })
            .or_insert((1, version));
    }
    let truncated = grouped.len() > limit;
    let templates = grouped
        .into_iter()
        .take(limit)
        .map(|(template_id, (version_count, latest))| {
            let alias = aliases.get(&template_id);
            let mut summary = json!({
                "templateId": template_id,
                "name": latest.value.name,
                "description": latest.value.description,
                "latestVersion": latest.value.version,
                "latestPublishedAtTs": latest.value.published_at_ts,
                "versionCount": version_count,
                "activeVersion": alias.and_then(|alias| alias.value.active_version),
                "disabledVersions": alias
                    .map(|alias| alias.value.disabled_versions.clone())
                    .unwrap_or_default(),
                "aliasStoreRevision": alias.map(|alias| alias.revision),
            });
            sanitize_public_json(&mut summary);
            summary
        })
        .collect::<Vec<_>>();
    Json(json!({
        "templates": templates,
        "truncated": truncated,
        "versionScanTruncated": version_scan_truncated,
        "limit": limit,
    }))
    .into_response()
}

async fn graph_template_versions_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<TemplateVersionListQuery>,
) -> Response {
    if let Err(error) = validate_identifier("templateId", &template_id) {
        return bad_graph_request(error);
    }
    let limit = match bounded_limit(
        "limit",
        query.limit,
        DEFAULT_GRAPH_LIST_LIMIT,
        MAX_GRAPH_LIST_LIMIT,
    ) {
        Ok(limit) => limit,
        Err(error) => return bad_graph_request(error),
    };
    let graph = require_graph!(runtime);
    let store = graph.store();
    let mut versions = match store.list_template_versions(&template_id) {
        Ok(versions) => versions,
        Err(error) => return graph_internal_error("listTemplateVersions", &error),
    };
    versions.reverse();
    let truncated = versions.len() > limit;
    versions.truncate(limit);
    let alias = match store.get_alias(&template_id) {
        Ok(alias) => alias.as_ref().map(stored_public_json),
        Err(error) => return graph_internal_error("getTemplateAlias", &error),
    };
    Json(json!({
        "templateId": template_id,
        "alias": alias,
        "versions": versions.iter().map(template_version_summary_json).collect::<Vec<_>>(),
        "truncated": truncated,
        "limit": limit,
    }))
    .into_response()
}

async fn graph_template_version_handler(
    Path((template_id, version)): Path<(String, u64)>,
    State(runtime): State<Arc<Runtime>>,
) -> Response {
    if let Err(error) = validate_identifier("templateId", &template_id) {
        return bad_graph_request(error);
    }
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    match manager.resolve(&template_id, TemplateSelector::Version(version)) {
        Ok(template) => Json(json!({
            "templateVersion": stored_public_json(&template),
            "selector": { "type": "version", "version": version },
        }))
        .into_response(),
        Err(error) => graph_operation_error("resolveTemplateVersion", &error),
    }
}

async fn graph_template_active_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
) -> Response {
    if let Err(error) = validate_identifier("templateId", &template_id) {
        return bad_graph_request(error);
    }
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    match manager.resolve(&template_id, TemplateSelector::Active) {
        Ok(template) => Json(json!({
            "templateVersion": stored_public_json(&template),
            "selector": { "type": "active" },
        }))
        .into_response(),
        Err(error) => graph_operation_error("resolveActiveTemplate", &error),
    }
}

async fn graph_template_activate_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<TemplateActivateBody>,
) -> Response {
    if let Err(error) = validate_identifier("templateId", &template_id) {
        return bad_graph_request(error);
    }
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    match manager.set_active_alias(
        &template_id,
        body.version,
        body.expected_revision,
        current_timestamp(),
    ) {
        Ok(alias) => (
            if body.expected_revision == 0 {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(json!({ "ok": true, "alias": stored_public_json(&alias) })),
        )
            .into_response(),
        Err(error) => graph_operation_error("activateTemplate", &error),
    }
}

async fn graph_template_rollback_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<TemplateRollbackBody>,
) -> Response {
    if let Err(error) = validate_identifier("templateId", &template_id) {
        return bad_graph_request(error);
    }
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    match manager.rollback_alias(
        &template_id,
        body.target_version,
        body.expected_revision,
        current_timestamp(),
    ) {
        Ok(alias) => {
            Json(json!({ "ok": true, "alias": stored_public_json(&alias) })).into_response()
        }
        Err(error) => graph_operation_error("rollbackTemplate", &error),
    }
}

async fn graph_template_disable_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<TemplateDisableBody>,
) -> Response {
    if let Err(error) = validate_identifier("templateId", &template_id) {
        return bad_graph_request(error);
    }
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    match manager.disable_active_alias(&template_id, body.expected_revision, current_timestamp()) {
        Ok(alias) => {
            Json(json!({ "ok": true, "alias": stored_public_json(&alias) })).into_response()
        }
        Err(error) => graph_operation_error("disableTemplate", &error),
    }
}

async fn graph_template_run_handler(
    Path(template_id): Path<String>,
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<TemplateInvocationBody>,
) -> Response {
    if let Err(error) = validate_identifier("templateId", &template_id)
        .and_then(|_| validate_identifier("threadId", &body.thread_id))
        .and_then(|_| validate_json_object("inputs", &body.inputs))
        .and_then(|_| validate_json_size("inputs", &body.inputs, MAX_GRAPH_INPUT_BYTES))
    {
        return bad_graph_request(error);
    }
    let selector = match body.selector {
        TemplateInvocationSelector::Active => TemplateSelector::Active,
        TemplateInvocationSelector::Version { version } => TemplateSelector::Version(version),
    };
    let graph = require_graph!(runtime);
    let manager = TemplateManager::new(graph.store().clone());
    let template = match manager.resolve(&template_id, selector) {
        Ok(template) => template,
        Err(error) => return graph_operation_error("resolveTemplateForRun", &error),
    };
    if let Err(error) = validate_template_inputs(&template.value, &body.inputs) {
        return bad_graph_request(error);
    }
    let template_version = template.value.version;
    let mut request =
        GraphRunRequest::new(body.thread_id, template.value.graph.clone(), body.inputs);
    request.template = Some(TemplateRef {
        template_id: template_id.clone(),
        version: template_version,
    });
    match graph.run(request).await {
        Ok(run) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "template": {
                    "templateId": template_id,
                    "version": template_version,
                },
                "run": public_json(&run),
            })),
        )
            .into_response(),
        Err(error) => graph_operation_error("runTemplate", &error),
    }
}

async fn chat_handler(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    Json(body): Json<ChatRequest>,
) -> axum::response::Response {
    let session_id = match body.session_id.as_deref() {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "missing sessionId — call POST /chat/new first" })),
            )
                .into_response();
        }
    };

    let session: Arc<SessionAgent> = match runtime.get_session(&session_id).await {
        Some(s) => s,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("unknown session {session_id}") })),
            )
                .into_response();
        }
    };

    let message_id = body
        .message_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let request_id = uuid::Uuid::new_v4().to_string();
    tracing::info!(
        request_id = %request_id,
        session_id = %session_id,
        "chat request received"
    );

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let canonical_message = body
        .canonical_message
        .clone()
        .unwrap_or_else(|| body.message.clone());
    let model_message = body
        .model_message
        .clone()
        .unwrap_or_else(|| canonical_message.clone());
    use crate::harness::inbox::{self, InputKind};
    let kind = body.input_kind;
    let harness = body.harness.clone();
    let (resolved_attachments, attachment_parts) = match resolve_chat_attachments(&body.attachments)
    {
        Ok(resolved) => resolved,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
        }
    };
    let display_text = canonical_message.clone();
    let user_parts = match request_parts(body, !resolved_attachments.is_empty()) {
        Ok(parts) => parts,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
        }
    };

    let req_id = request_id.clone();
    let sess_id = session_id.clone();

    let image_only_parts: Vec<ChatContentPart> = attachment_parts
        .iter()
        .filter(|part| matches!(part, ChatContentPart::Image { .. }))
        .cloned()
        .collect();
    let mut canonical_parts = if canonical_message.is_empty() {
        user_parts.clone()
    } else {
        vec![ChatContentPart::text(canonical_message)]
    };
    if canonical_parts.is_empty() {
        canonical_parts = attachment_parts.clone();
    } else {
        canonical_parts.extend(image_only_parts);
    }
    let mut model_parts = if model_message.is_empty() {
        user_parts
    } else {
        vec![ChatContentPart::text(model_message)]
    };
    model_parts.extend(attachment_parts);
    let digest = match inbox::digest(kind, &canonical_parts, &model_parts, &harness) {
        Ok(value) => value,
        Err(error) => return internal_error("chatDigest", &error),
    };
    let state = runtime.store.shared_state();
    if kind != InputKind::Followup {
        match inbox::replay(&state, &session_id, &message_id, &digest) {
            Ok(Some(r)) => {
                let mut response = (StatusCode::OK, Json(json!({"input":r}))).into_response();
                if let Ok(v) = HeaderValue::from_str(&r.request_id) {
                    response
                        .headers_mut()
                        .insert(HeaderName::from_static(DAEMON_REQUEST_ID_HEADER), v);
                }
                return response;
            }
            Ok(None) => {}
            Err(error) if error.to_string() == "idempotency_conflict" => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"code":"idempotency_conflict"})),
                )
                    .into_response()
            }
            Err(error) => return internal_error("chatReceipt", &error),
        }
    }
    match crate::runtime::chat_requests::lookup(&state, &session_id, &message_id, &digest) {
        Ok(Some(receipt)) => return replay_chat_receipt(&runtime, &session, receipt).await,
        Ok(None) => {}
        Err(error) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"idempotency_conflict","error":error.to_string()})),
            )
                .into_response()
        }
    }
    // Acquire an SSE connection permit. If all slots are full, return 503
    // so the client knows to retry later rather than opening unbounded
    // connections that exhaust memory and file descriptors.
    let _permit = match runtime.sse_permits.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            tracing::warn!(
                session_id = %session_id,
                request_id = %request_id,
                "SSE connection limit reached — rejecting with 503"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "too many concurrent connections — please retry later"
                })),
            )
                .into_response();
        }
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
        .is_some_and(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("respond-async"))
        });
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
            let message = error.to_string();
            let status = match message.as_str() {
                "idempotency_conflict" => StatusCode::CONFLICT,
                "session input queue full" => StatusCode::TOO_MANY_REQUESTS,
                _ => StatusCode::BAD_REQUEST,
            };
            return (status, Json(json!({"code":message}))).into_response();
        }
    };
    if !admitted.fresh && kind == InputKind::Followup {
        return replay_chat_receipt(&runtime, &session, admitted.record.admission).await;
    }
    let input = admitted.record;
    let accepted =
        receipt_only.then(|| json!({"request":receipt,"input":input.receipt,"phase":"accepted"}));
    let stop = runtime.queue_stop.clone();
    let wake = session.subscribe_queue();
    if kind != InputKind::Followup {
        let mut response =
            (StatusCode::ACCEPTED, Json(json!({"input":input.receipt}))).into_response();
        if let Ok(value) = HeaderValue::from_str(&input.receipt.request_id) {
            response
                .headers_mut()
                .insert(HeaderName::from_static(DAEMON_REQUEST_ID_HEADER), value);
        }
        if kind == InputKind::Steer && admitted.fresh {
            runtime
                .spawn_tracked(async move {
                    let _permit = _permit;
                    if let Err(e) = session.run_queued(prepared, input, stop, wake).await {
                        tracing::warn!(error=%e,"queued steering turn stopped");
                    }
                })
                .await;
        }
        return response;
    }
    let run_id = prepared.run_context().run_id.clone();
    let subscriber = prepared.subscribe();
    let abort_handle = prepared.abort_handle();
    let transport_context = runtime.context.clone();
    let preview_owner = headers
        .get("x-miumiu-harness-drafts")
        .is_some_and(|v| v == "1")
        .then(|| runtime.harness().clone());

    runtime
        .spawn_tracked(async move {
            // Keep the permit alive for the duration of the turn. It is
            // automatically released when this task exits (via Drop).
            let _permit = _permit;

            tracing::info!(
                request_id = %req_id,
                session_id = %sess_id,
                "starting turn execution"
            );
            drive_chat_sse(
                session.run_queued(prepared, input, stop, wake),
                subscriber,
                tx,
                abort_handle,
                &req_id,
                &sess_id,
                Some(transport_context),
                preview_owner,
            )
            .await;
        })
        .await;

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let boxed: ChatEventStream = Box::pin(stream);
    let mut response = match accepted {
        Some(value) => (StatusCode::ACCEPTED, Json(value)).into_response(),
        None => Sse::new(boxed).into_response(),
    };
    if let Ok(value) = axum::http::header::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(
            axum::http::header::HeaderName::from_static(DAEMON_REQUEST_ID_HEADER),
            value,
        );
    }
    if let Ok(value) = HeaderValue::from_str(&run_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-miumiu-run-id"), value);
    }
    if let Ok(value) = HeaderValue::from_str(&message_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-miumiu-message-id"), value);
    }
    response
}

async fn replay_chat_receipt(
    runtime: &Runtime,
    session: &SessionAgent,
    receipt: crate::runtime::chat_requests::ChatRequestReceipt,
) -> Response {
    let run = match crate::runtime::run::RunEngine::new(runtime.store.clone())
        .get_run(&receipt.run.run_id)
    {
        Ok(run) => run,
        Err(error) => return internal_error("chatReceipt", &error),
    };
    let input = match crate::harness::inbox::receipt(
        &runtime.store.shared_state(),
        session.session_id(),
        &receipt.message_id,
    ) {
        Ok(v) => v,
        Err(e) => return internal_error("chatInputReceipt", &e),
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
    let work_receipts = if let Some(intake) = runtime.work_intake() {
        match intake
            .receipts(&receipt.session_id, &receipt.message_id)
            .await
        {
            Ok(receipts) => receipts,
            Err(error) => return internal_error("workReceipts", &error),
        }
    } else {
        vec![]
    };
    let request_id = receipt.request_id.clone();
    let message_id = receipt.message_id.clone();
    let mut response = Json(json!({"request":receipt, "status":status,"input":input,
        "sessionRead":{"sessionId":session.session_id()}, "workReceipts":work_receipts}))
    .into_response();
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(DAEMON_REQUEST_ID_HEADER), value);
    }
    if let Ok(value) = HeaderValue::from_str(&message_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-miumiu-message-id"), value);
    }
    response
}

async fn drive_chat_sse<F>(
    turn: F,
    mut subscriber: tokio::sync::broadcast::Receiver<AgentEvent>,
    tx: tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    _abort_handle: Arc<std::sync::atomic::AtomicBool>,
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
                        tracing::error!(
                            request_id,
                            session_id,
                            "chat turn failed: {error}"
                        );
                        if client_connected {
                            forward_sse(
                                &tx,
                                &mut client_connected,
                                error_event(sanitize_error(&error)),
                            )
                            .await;
                        }
                        break;
                    }
                    if terminal_event_seen || !agent_events_open {
                        break;
                    }
                }
                // Periodic heartbeat to keep the connection alive during long
                // model turns or slow tool executions.
                _ = tokio::time::sleep(Duration::from_secs(SSE_HEARTBEAT_INTERVAL_SECS)), if client_connected => {
                    // Send an empty-data event as a keepalive. SSE clients
                    // treat events without an event type as no-ops.
                    forward_sse(&tx, &mut client_connected, Event::default().data("")).await;
                }
                // Agent event from the broadcast channel.
                event = subscriber.recv(), if agent_events_open => {
                    match event {
                        Ok(AgentEvent::Done { stop_reason, .. }) => {
                            terminal_event_seen = true;
                            if client_connected {
                                forward_sse(
                                    &tx,
                                    &mut client_connected,
                                    done_event(stop_reason.to_string()),
                                )
                                .await;
                            }
                            tracing::info!(
                                request_id,
                                session_id,
                                "turn completed successfully"
                            );
                            if turn_completed {
                                break;
                            }
                        }
                        Ok(AgentEvent::Error { message }) => {
                            terminal_event_seen = true;
                            if client_connected {
                                forward_sse(
                                    &tx,
                                    &mut client_connected,
                                    error_event(sanitize_error_str(&message)),
                                )
                                .await;
                            }
                            if turn_completed {
                                break;
                            }
                        }
                        Ok(agent_event) => {
                            if let AgentEvent::TextDelta { delta } | AgentEvent::Reasoning { delta } = &agent_event {
                                let name = if matches!(agent_event, AgentEvent::TextDelta { .. }) { "text_delta" } else { "reasoning" };
                                for part in presentation::text_chunks(delta) {
                                    if client_connected {
                                        forward_sse(&tx, &mut client_connected, Event::default().event(name).data(part)).await;
                                    }
                                }
                                continue;
                            }
                            if let Some(event) = presentation::tool_event(&agent_event, context.as_deref(), session_id).await {
                                if client_connected { forward_sse(&tx, &mut client_connected, event).await; }
                                continue;
                            }
                            let sse_event = match &agent_event {
                                AgentEvent::HarnessDraft { draft } => {
                                    let Some(owner)=preview_owner.as_ref() else {continue;};
                                    let current=owner.ledger().snapshot(&draft.key.run_id).ok().flatten()
                                        .and_then(|s|owner.current_draft(&s));
                                    if !current.is_some_and(|d|d.key==draft.key && d.live_sequence==draft.live_sequence) {continue;}
                                    json_event("harness_draft",json!(draft))
                                }
                                AgentEvent::TurnStart { turn } => {
                                    json_event("turn_start", json!({ "turn": turn }))
                                }
                                AgentEvent::Progress {
                                    epoch,
                                    model_iterations,
                                    compacted_messages,
                                    usage,
                                } => json_event(
                                    "progress",
                                    json!({
                                        "epoch": epoch,
                                        "modelIterations": model_iterations,
                                        "compactedMessages": compacted_messages,
                                        "usage": usage,
                                    }),
                                ),
                                // Done/Error handled above; this arm is for
                                // any future variants we haven't matched.
                                _ => continue,
                            };
                            if client_connected {
                                forward_sse(&tx, &mut client_connected, sse_event).await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            // Lag invalidates only this subscription. The daemon still owns the turn.
                            terminal_event_seen = true;
                            agent_events_open = false;
                            if client_connected {
                                forward_sse(
                                    &tx,
                                    &mut client_connected,
                                    error_event(format!("dropped {n} events (slow client)")),
                                )
                                .await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            agent_events_open = false;
                            if turn_completed {
                                break;
                            }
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
) -> Response {
    let request_id = headers
        .get(DAEMON_REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if request_id.is_empty() {
        return bad_graph_request("missing x-miumiu-request-id");
    }
    let status = if let Some(session) = runtime.get_session(&session_id).await {
        session.cancel_input_request(request_id)
    } else {
        match crate::harness::inbox::withdraw(runtime.store.state(), &session_id, request_id) {
            Ok(true) => Ok("withdrawn"),
            Ok(false) => match runtime.get_session(&session_id).await {
                Some(session) => session.cancel_input_request(request_id),
                None => {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error":format!("unknown session {session_id}")})),
                    )
                        .into_response()
                }
            },
            Err(error) => Err(error),
        }
    };
    let status = match status {
        Ok(v) => v,
        Err(e) => return internal_error("withdrawInput", &e),
    };
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "sessionId": session_id,
            "status": status
        })),
    )
        .into_response()
}

fn json_event(event_name: &str, payload: Value) -> Event {
    Event::default().event(event_name).data(payload.to_string())
}

fn done_event(stop_reason: impl Into<String>) -> Event {
    Event::default().event("done").data(stop_reason.into())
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
            .map_err(|error| format!("attachment '{trimmed}' cannot be accessed: {error}"))?;
        let meta = std::fs::metadata(&canonical).map_err(|error| {
            format!(
                "attachment '{}' cannot be inspected: {error}",
                canonical.display()
            )
        })?;
        if !meta.is_file() {
            return Err(format!(
                "attachment '{}' must be a regular file",
                canonical.display()
            ));
        }
        let (detected_mime, is_image) = crate::runtime::conversation::mime_type_for_path(&canonical);
        let size_bytes = meta.len();
        if is_image && size_bytes > MAX_CHAT_IMAGE_BYTES {
            return Err(format!(
                "image attachment '{}' exceeds 32 MiB limit",
                canonical.display()
            ));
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
            parts.push(ChatContentPart::text(format!(
                "[Attached file: {name} ({canonical_path})]"
            )));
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

fn request_parts(body: ChatRequest, allow_empty: bool) -> Result<Vec<ChatContentPart>, String> {
    if !body.message.is_empty() {
        return Ok(vec![ChatContentPart::text(body.message)]);
    }

    let Some(message) = body
        .messages
        .into_iter()
        .rev()
        .find(|message| message.role == "user")
    else {
        return if allow_empty {
            Ok(Vec::new())
        } else {
            Err("missing message or user messages".to_string())
        };
    };

    match message.content {
        IncomingChatContent::Text(text) => {
            if text.is_empty() && allow_empty {
                Ok(Vec::new())
            } else {
                Ok(vec![ChatContentPart::text(text)])
            }
        }
        IncomingChatContent::Parts(parts) if parts.is_empty() => {
            if allow_empty {
                Ok(Vec::new())
            } else {
                Err("user message content parts cannot be empty".to_string())
            }
        }
        IncomingChatContent::Parts(parts) => Ok(parts),
    }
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
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
            "memory operator capability has an invalid format"
        );
        runtime.recover_chat_queue().await?;
        let rate_limiter = RateLimiter::new(60); // 60-second sliding window

        let data_root = runtime.paths().root.clone();
        let app = Router::new()
            .merge(super::work::routes())
            .merge(super::harness::routes())
            .route("/health", get(health_handler))
            .route("/metrics", get(metrics_handler))
            .route("/reload", post(reload_handler))
            .route("/v1/bootstrap", get(bootstrap_handler))
            .route("/v1/setup/status", get(setup_status_handler))
            .route("/v1/setup", post(setup_handler))
            .route("/v1/setup/skip", post(setup_skip_handler))
            .route(
                "/v1/settings",
                get(settings_get_handler).post(settings_update_handler),
            )
            .route("/v1/events", get(event_stream_handler))
            .route(
                "/v1/projects",
                get(list_projects_handler).post(create_project_handler),
            )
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
            .route(
                "/v1/sessions/{session_id}/commands",
                post(session_command_handler),
            )
            .route(
                "/v1/sessions/{session_id}/notices",
                post(session_notice_handler),
            )
            .route(
                "/v1/sessions/{session_id}/clear",
                post(session_clear_handler),
            )
            .route(
                "/v1/sessions/{session_id}/history",
                post(session_history_handler),
            )
            .route(
                "/v1/sessions/{session_id}/fork",
                post(fork_session_handler),
            )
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
            .route(
                "/chat",
                post(chat_handler).layer(DefaultBodyLimit::max(MAX_CHAT_BODY_BYTES)),
            )
            .route("/context/read", post(context_read_handler))
            .route("/context/source-text", post(context_text_handler))
            .route("/context/actions/bind", post(context_bind_action_handler))
            .route(
                "/graph/runs/{run_id}/constraints",
                post(graph_constraints_handler),
            )
            .route("/memory/search", get(memory_search_handler))
            .route("/memory/{id}/retract", post(memory_retract_handler))
            .route(
                "/memory/operator",
                post(memory_operator_handler)
                    .layer(DefaultBodyLimit::max(MAX_MEMORY_OPERATOR_JSON_BYTES)),
            )
            .route(
                "/memory/artifacts/snapshots",
                post(artifact_snapshot_upload_handler).layer(
                    tower_http::limit::RequestBodyLimitLayer::new(MAX_ARTIFACT_UPLOAD_BYTES),
                ),
            )
            .route(
                "/memory/artifacts/snapshots/{snapshot_id}/content",
                get(artifact_snapshot_download_handler),
            )
            .route(
                "/memory/evidence/{evidence_id}/source",
                get(evidence_source_download_handler),
            )
            .route("/workflows", get(workflows_handler))
            .route("/workflows/{id}/run", post(workflow_run_handler))
            .route("/workflows/{id}/runs", get(workflow_runs_handler))
            .route("/rhai/{name}/run", post(rhai_run_handler))
            .route("/graph/runs/dynamic", post(graph_dynamic_run_handler))
            .route("/graph/runs", get(graph_runs_handler))
            .route("/graph/runs/{run_id}", get(graph_run_detail_handler))
            .route("/graph/runs/{run_id}/cancel", post(graph_cancel_handler))
            .route("/graph/runs/{run_id}/suspend", post(graph_suspend_handler))
            .route("/graph/runs/{run_id}/resume", post(graph_resume_handler))
            .route(
                "/graph/runs/{run_id}/approval",
                post(graph_approval_handler),
            )
            .route("/graph/runs/{run_id}/effect", post(graph_effect_handler))
            .route("/graph/candidates", get(graph_candidates_handler))
            .route(
                "/graph/candidates/from-success",
                post(graph_candidate_draft_handler),
            )
            .route(
                "/graph/candidates/{candidate_id}",
                get(graph_candidate_handler),
            )
            .route(
                "/graph/candidates/{candidate_id}/validate",
                post(graph_candidate_validate_handler),
            )
            .route(
                "/graph/candidates/{candidate_id}/runs",
                post(graph_candidate_test_run_handler),
            )
            .route(
                "/graph/candidates/{candidate_id}/promote",
                post(graph_candidate_promote_handler),
            )
            .route("/graph/templates", get(graph_templates_handler))
            .route(
                "/graph/templates/{template_id}/versions",
                get(graph_template_versions_handler),
            )
            .route(
                "/graph/templates/{template_id}/versions/{version}",
                get(graph_template_version_handler),
            )
            .route(
                "/graph/templates/{template_id}/active",
                get(graph_template_active_handler),
            )
            .route(
                "/graph/templates/{template_id}/activate",
                post(graph_template_activate_handler),
            )
            .route(
                "/graph/templates/{template_id}/rollback",
                post(graph_template_rollback_handler),
            )
            .route(
                "/graph/templates/{template_id}/disable",
                post(graph_template_disable_handler),
            )
            .route(
                "/graph/templates/{template_id}/runs",
                post(graph_template_run_handler),
            )
            // Middleware stack is applied bottom-up. Authentication is outer
            // to rate limiting and all body extractors, so rejected requests
            // are never buffered. Body limits are route-specific above.
            .layer(middleware::from_fn_with_state(
                rate_limiter,
                rate_limit_middleware,
            ))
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
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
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

    /// Wait for Axum to finish draining after its shutdown signal.
    ///
    /// A stuck connection must not keep daemon teardown open-ended, so the
    /// retained server task is aborted once `timeout` elapses.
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
    use crate::memory::system::MemoryEvidenceCitation;
    use mmdb::native_memory::{
        ClaimId, EvidenceClass, EvidenceId, EvidenceLifecycleTruth, RecallEvidenceCitation,
        RecordRef, Scope, TemporalFacts,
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
        fn compiled_providers() -> &'static [crate::llm::types::ProviderId] {
            &[crate::llm::types::ProviderId::OpenRouter]
        }
    }

    async fn transport_test_runtime() -> (tempfile::TempDir, Arc<Runtime>) {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(&paths.config, json!({
            "workspaceRoot":temp.path(),
            "agents":crate::runtime::config::AgentProfilesConfig::from_profile(<TransportTestBundle as crate::composition::Bundle>::default_profile()),
            "llm":{"providers":{
                "openrouter":{"apiKey":"stub","baseUrl":"http://127.0.0.1:1"},
                "openai":{"apiKey":"stub","baseUrl":"http://127.0.0.1:1","models":{"transport-openai":{"name":"Transport OpenAI","limit":{"context":32768,"output":1024}}}}
            },"routing":{
                "chat":{"provider":"openrouter","model":"transport-original"},
                "general":{"provider":"openrouter","model":"transport-original"},
                "memory_dream":{"provider":"openrouter","model":"transport-original"},
                "memory_lawyer":{"provider":"openrouter","model":"transport-original"}
            }}
        }).to_string()).unwrap();
        let runtime = Arc::new(Runtime::start::<TransportTestBundle>(&paths).await.unwrap());
        (temp, runtime)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_message_identity_replays_receipt_and_conflicting_body_never_starts_another_run() {
        use crate::daemon::client::{ChatResponse, ChatSubmission};
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let session = server.client.create_session().await.unwrap();
        let submission = ChatSubmission::new(
            "Only this is the human original.".into(),
            "Expanded reference text is not human authority.".into(),
        );
        let response = server
            .client
            .submit_chat(&session, &submission)
            .await
            .unwrap();
        let request_id = match response {
            ChatResponse::Stream {
                request_id,
                mut events,
            } => {
                tokio::time::timeout(Duration::from_secs(15), async {
                    while events.recv().await.is_some() {}
                })
                .await
                .unwrap();
                events.shutdown().await;
                request_id
            }
            _ => panic!("first request must stream"),
        };
        let first = match server
            .client
            .submit_chat(&session, &submission)
            .await
            .unwrap()
        {
            ChatResponse::Existing(receipt) => receipt,
            _ => panic!("duplicate must be JSON receipt"),
        };
        assert_eq!(first.request.request_id, request_id);
        let working = server
            .client
            .read_working_context(&session, &first.request.run.run_id)
            .await
            .unwrap()
            .expect("ordinary run has a working-context original");
        assert_eq!(working.run_id, first.request.run.run_id);
        assert!(working.revision >= 1);
        assert!(working.source_count > 0);
        let encoded = serde_json::to_string(&working).unwrap();
        assert!(!encoded.contains(&submission.canonical_message));
        assert!(!encoded.contains(&submission.model_message));
        assert!(server
            .client
            .read_working_context("other-session", &first.request.run.run_id)
            .await
            .unwrap()
            .is_none());
        runtime
            .store
            .claim_internal_session(
                "reserved-work-intake",
                crate::runtime::store::InternalSessionPurpose::WorkIntake,
            )
            .unwrap();
        assert!(server
            .client
            .read_working_context("reserved-work-intake", &first.request.run.run_id)
            .await
            .unwrap()
            .is_none());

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
        let turns = runtime
            .store
            .load_conversation_turns(&session)
            .await
            .unwrap();
        assert_eq!(
            turns
                .iter()
                .filter(|t| t.run_kind == crate::runtime::run::RunKind::Chat)
                .count(),
            1
        );
        assert!(
            matches!(&turns[0].items[0].content,crate::runtime::conversation::ConversationItemContent::UserMessage{text, ..} if text==&submission.canonical_message)
        );
        let fresh = ChatSubmission::new(
            submission.canonical_message.clone(),
            submission.model_message.clone(),
        );
        match server.client.submit_chat(&session, &fresh).await.unwrap() {
            ChatResponse::Stream {
                request_id: second,
                events,
            } => {
                assert_ne!(second, request_id);
                events.shutdown().await;
            }
            _ => panic!("new identity with identical content is a new request"),
        }
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_route_and_catalog_use_actual_runtime_adapters() {
        use crate::llm::types::{ProviderId, TaskType};
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        assert!(runtime
            .llm_registry
            .provider(ProviderId::OpenAi)
            .unwrap()
            .is_authenticated());
        assert!(!runtime.router().has_provider(ProviderId::OpenAi));
        assert!(runtime.router().has_provider(ProviderId::OpenRouter));
        assert!(runtime
            .llm_registry
            .get_model(ProviderId::OpenAi, "transport-openai")
            .is_some());
        let result: anyhow::Result<Value> = server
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
        assert!(result.is_err());
        assert_eq!(
            runtime
                .llm_registry
                .route_for(TaskType::Chat)
                .unwrap()
                .model,
            "transport-original"
        );
        let bootstrap = server.client.bootstrap().await.unwrap();
        assert!(bootstrap
            .providers
            .iter()
            .any(|provider| provider.id == ProviderId::OpenRouter));
        assert!(bootstrap
            .providers
            .iter()
            .all(|provider| provider.id != ProviderId::OpenAi));
        assert!(bootstrap
            .models
            .iter()
            .all(|model| model.info.provider != ProviderId::OpenAi));
        let catalog: Value = server.client.get_json("/v1/catalog", &[]).await.unwrap();
        assert!(catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["info"]["provider"] != "openai"));
        assert!(catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["info"]["provider"] == "openrouter"));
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
            runtime
                .llm_registry
                .route_for(TaskType::Chat)
                .unwrap()
                .model,
            "transport-supported"
        );
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_pagination_resumes_same_cursor_after_daemon_rate_limit() {
        use crate::runtime::conversation::ConversationTurnRecord;
        use crate::runtime::run::RunKind;
        let limiter = RateLimiter::new(1);
        let page_limiter = limiter.clone();
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let page_requested = requested.clone();
        let throttled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_throttles = throttled.clone();
        let router = Router::new()
            .route(
                "/v1/sessions/{session}",
                get(move |Query(query): Query<HashMap<String, String>>| {
                    let limiter = page_limiter.clone();
                    let requested = page_requested.clone();
                    async move {
                        let cursor = query.get("cursor").cloned();
                        let index = match cursor.as_deref() {
                            None => 0,
                            Some("page-1") => 1,
                            Some("page-2") => 2,
                            _ => panic!("unexpected cursor"),
                        };
                        requested.lock().unwrap().push(cursor);
                        if index == 0 {
                            // Other requests have consumed this peer's shared
                            // budget between page one and page two.
                            while limiter.check("other:ip:unknown-peer", 60).is_ok() {}
                        }
                        Json(SessionSnapshot {
                            session_id: "default".into(),
                            conversations: vec![ConversationTurnRecord::new(
                                "default",
                                format!("run-{index}"),
                                RunKind::Workflow,
                                format!("page {index}"),
                            )],
                            tools: Vec::new(),
                            next_cursor: (index < 2).then(|| format!("page-{}", index + 1)),
                        })
                    }
                }),
            )
            .layer(middleware::from_fn_with_state(
                limiter,
                rate_limit_middleware,
            ))
            .layer(middleware::from_fn(move |request: Request, next: Next| {
                let throttled = observed_throttles.clone();
                async move {
                    let response = next.run(request).await;
                    if response.status() == StatusCode::TOO_MANY_REQUESTS {
                        assert_eq!(response.headers()["retry-after"], "1");
                        throttled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    response
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = crate::daemon::client::DaemonClient::connected_for_test(
            port,
            "transport-test-capability-00000000".into(),
        );
        let snapshot = tokio::time::timeout(Duration::from_secs(10), client.session("default"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            snapshot
                .conversations
                .iter()
                .map(|turn| turn.run_id.as_str())
                .collect::<Vec<_>>(),
            ["run-0", "run-1", "run-2"]
        );
        assert_eq!(
            *requested.lock().unwrap(),
            [None, Some("page-1".into()), Some("page-2".into())]
        );
        assert!(throttled.load(std::sync::atomic::Ordering::SeqCst) > 0);
        task.abort();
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
        let read = original_server
            .client
            .execute_tool("large-read", "default", "read", json!({"path":"large.txt"}))
            .await
            .unwrap();
        assert!(read.result.success);
        assert_eq!(read.result.output["content"], original);
        assert_eq!(read.result.output["truncated"], false);
        let full_result = serde_json::to_string(&read.result).unwrap();
        let start = AgentEvent::ToolStart {
            tool_name: "read".into(),
            tool_call_id: "large-arguments".into(),
            arguments: json!({"path":"large.txt","note":"x".repeat(2*1024*1024)}),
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
                result: full_result.clone(),
                success: read.result.success,
                outcome: read.result.outcome,
                error: read.result.error.clone(),
            },
            AgentEvent::TextDelta { delta: "A".into() },
            AgentEvent::TextDelta { delta: "\n".into() },
            AgentEvent::TextDelta { delta: "B".into() },
            AgentEvent::TextDelta { delta: large_delta },
            AgentEvent::Reasoning {
                delta: String::new(),
            },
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
                        Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = crate::daemon::client::DaemonClient::connected_for_test(
            port,
            "transport-test-capability-00000000".into(),
        );
        let mut events = client.chat_events("default", "read").await.unwrap();
        let mut text = String::new();
        let mut source_sequence = None;
        let mut start_sequence = None;
        let mut saw_done = false;
        let mut saw_empty = false;
        while let Some(event) = tokio::time::timeout(Duration::from_secs(15), events.recv())
            .await
            .unwrap()
        {
            match event.unwrap() {
                AgentEvent::TextDelta { delta } => {
                    assert!(delta.len() <= crate::daemon::protocol::MAX_TRANSPORT_FIELD_BYTES);
                    text.push_str(&delta);
                }
                AgentEvent::Reasoning { delta } => {
                    assert!(delta.is_empty());
                    saw_empty = true;
                }
                AgentEvent::ToolStart {
                    arguments,
                    effect_contract,
                    ..
                } => {
                    assert_eq!(effect_contract, ToolEffectContract::read_only());
                    assert_eq!(arguments["preview"], true);
                    start_sequence = arguments["original"]["sequence"].as_u64();
                }
                AgentEvent::ToolEnd {
                    result,
                    success,
                    outcome,
                    ..
                } => {
                    assert!(success);
                    assert_eq!(outcome, read.result.outcome);
                    let preview: Value = serde_json::from_str(&result).unwrap();
                    assert!(preview["preview"].as_str().is_some());
                    source_sequence = preview["original"]["sequence"].as_u64();
                }
                AgentEvent::Done { .. } => saw_done = true,
                _ => panic!("unexpected transport event"),
            }
        }
        assert!(saw_done, "stream omitted the terminal event");
        assert!(saw_empty, "stream omitted the empty reasoning event");
        assert_eq!(text, expected_text);
        assert!(start_sequence.is_some());
        let sequence = source_sequence.unwrap();
        let mut offset = 0;
        let mut recovered = String::new();
        loop {
            let page = original_server
                .client
                .read_context_text(&crate::daemon::protocol::ContextTextRequest {
                    session: "default".into(),
                    sequence,
                    offset,
                    limit: 65536,
                })
                .await
                .unwrap();
            assert!(page.text.len() <= 65536);
            recovered.push_str(&page.text);
            match page.next_offset {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        let recovered: AgentEvent = serde_json::from_str(&recovered).unwrap();
        assert!(
            matches!(recovered, AgentEvent::ToolEnd { result, success:true, .. } if result == full_result)
        );
        task.abort();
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
            let text = format!("turn-{index}:{}", "z".repeat(256 * 1024));
            let mut turn = ConversationTurnRecord::new(
                "default",
                format!("page-turn-{index}"),
                RunKind::Workflow,
                text,
            );
            turn.status = ConversationStatus::Completed;
            runtime.store.upsert_conversation_turn(&turn).await.unwrap();
            expected.push(turn);
        }
        let mut wide =
            ConversationTurnRecord::new("default", "many-items", RunKind::Workflow, "wide turn");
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
        // A single assistant item can be large even when every original
        // fragment fits the native per-original reconstruction guard.
        let run = crate::runtime::run::RunContext::chat("default", runtime.feature_snapshot());
        let initial = ConversationTurnRecord::new(
            "default",
            &run.run_id,
            RunKind::Chat,
            "cumulative message",
        );
        let context_turn = runtime
            .context
            .begin_turn(
                run,
                vec![ChatContentPart::text("cumulative message")],
                initial,
                None,
            )
            .await
            .unwrap();
        context_turn
            .emit(AgentEvent::TurnStart { turn: 1 })
            .await
            .unwrap();
        let fragment = "c".repeat(256 * 1024);
        for _ in 0..9 {
            context_turn
                .emit(AgentEvent::TextDelta {
                    delta: fragment.clone(),
                })
                .await
                .unwrap();
        }
        context_turn
            .finish_model(&rig_core::message::Message::assistant(fragment.repeat(9)))
            .await
            .unwrap();
        context_turn
            .emit(AgentEvent::Done {
                stop_reason: crate::llm::types::StopReason::Stop,
                usage: Default::default(),
            })
            .await
            .unwrap();
        let (completed, _) = context_turn.projected_turn().await;
        runtime
            .store
            .upsert_conversation_turn(&completed)
            .await
            .unwrap();
        expected.push(completed);
        assert!(serde_json::to_vec(&expected).unwrap().len() > 16 * 1024 * 1024);
        let first: SessionSnapshot = server
            .client
            .get_json("/v1/sessions/default", &[])
            .await
            .unwrap();
        assert!(
            serde_json::to_vec(&first).unwrap().len()
                <= crate::daemon::protocol::MAX_SESSION_PAGE_BYTES
        );
        assert!(first.next_cursor.is_some());
        let mut cursor = first.next_cursor.clone();
        let mut page_count = 1;
        while let Some(next) = cursor {
            let page: SessionSnapshot = server
                .client
                .get_json("/v1/sessions/default", &[("cursor", next)])
                .await
                .unwrap();
            assert!(
                serde_json::to_vec(&page).unwrap().len()
                    <= crate::daemon::protocol::MAX_SESSION_PAGE_BYTES
            );
            assert!(
                page.conversations
                    .iter()
                    .map(|turn| turn.items.len())
                    .sum::<usize>()
                    <= 64
            );
            page_count += 1;
            assert!(page_count < 15);
            cursor = page.next_cursor;
        }
        assert!(page_count > 2);
        let merged = server.client.session("default").await.unwrap();
        assert_eq!(merged.conversations.len(), expected.len());
        assert!(!merged.tools.is_empty());
        for (actual, original) in merged.conversations.iter().zip(&expected) {
            assert_eq!(actual.run_id, original.run_id);
            assert_eq!(actual.status, original.status);
            assert_eq!(actual.items.len(), original.items.len());
            for (item, original) in actual.items.iter().zip(&original.items) {
                assert_eq!(item.item_id, original.item_id);
            }
        }
        let source = merged.conversations[0].items[0]
            .source
            .clone()
            .expect("preview has original source pin");
        let source_page = runtime.context.read_payload(source, 0, 4096).await.unwrap();
        assert!(String::from_utf8(source_page.bytes)
            .unwrap()
            .contains("turn-0:"));
        let native = runtime
            .store
            .load_conversation_turns("default")
            .await
            .unwrap();
        assert!(
            matches!(&native[0].items[0].content, ConversationItemContent::UserMessage { text, .. } if text.len() > 256*1024)
        );
        assert!(
            matches!(&merged.conversations[0].items[0].content, ConversationItemContent::UserMessage { text, .. } if text.contains("Preview of") && text.contains("page-turn-0"))
        );
        server.client.clear_session("default").await.unwrap();
        let stale: anyhow::Result<SessionSnapshot> = server
            .client
            .get_json(
                "/v1/sessions/default",
                &[("cursor", first.next_cursor.unwrap())],
            )
            .await;
        assert!(stale.unwrap_err().to_string().contains("409"));
        assert!(server
            .client
            .session("default")
            .await
            .unwrap()
            .conversations
            .is_empty());
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_sse_bounds_cumulative_items_and_requests_paged_resync() {
        use crate::daemon::protocol::MAX_RUNTIME_EVENT_BYTES;
        use crate::runtime::conversation::{
            ConversationEvent, ConversationItemContent, ConversationStatus, ConversationTurnRecord,
        };
        use crate::runtime::run::{RunContext, RunKind};
        let (_temp, runtime) = transport_test_runtime().await;
        let text = "界".repeat(800_000);
        let run = RunContext::external("default", "large-runtime-item", runtime.feature_snapshot());
        let original = runtime
            .context
            .append(
                &run,
                "large-runtime-item:fragment".into(),
                mmdb::context::HistoryKind::Notice,
                json!({"text":text}),
            )
            .await
            .unwrap();
        let mut turn =
            ConversationTurnRecord::new("default", "large-runtime-item", RunKind::Chat, "input");
        let mut item = turn.items[0].clone();
        item.item_id = "large-runtime-item:assistant".into();
        item.sequence = 1;
        item.revision = 23;
        item.status = ConversationStatus::Completed;
        item.source = Some(original.pin.clone());
        item.content = ConversationItemContent::AssistantMessage { text: text.clone() };
        turn.items.push(item.clone());
        let events = vec![
            presentation::runtime_event(
                1,
                DaemonEventPayload::Conversation(ConversationEvent::ItemCompleted {
                    session_id: "default".into(),
                    run_id: turn.run_id.clone(),
                    item: item.clone(),
                }),
            ),
            presentation::runtime_event(
                2,
                DaemonEventPayload::Conversation(ConversationEvent::ItemDelta {
                    session_id: "default".into(),
                    run_id: turn.run_id.clone(),
                    item_id: item.item_id.clone(),
                    revision: 24,
                    delta: text,
                }),
            ),
            presentation::runtime_event(
                3,
                DaemonEventPayload::Conversation(ConversationEvent::TurnStarted {
                    session_id: "default".into(),
                    run_id: turn.run_id.clone(),
                    turn,
                }),
            ),
        ];
        let frames = Arc::new(
            events
                .into_iter()
                .map(|event| {
                    let json = serde_json::to_string(&event).unwrap();
                    assert!(json.len() <= MAX_RUNTIME_EVENT_BYTES);
                    json
                })
                .collect::<Vec<_>>(),
        );
        let app = Router::new().route(
            "/v1/events",
            get(move || {
                let frames = frames.clone();
                async move {
                    let events = frames
                        .iter()
                        .map(|json| {
                            Ok::<_, Infallible>(Event::default().event("runtime").data(json))
                        })
                        .collect::<Vec<_>>();
                    Sse::new(futures::stream::iter(events))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = crate::daemon::client::DaemonClient::connected_for_test(
            port,
            "transport-test-capability-00000000".into(),
        );
        let mut received = client.runtime_events("default").await.unwrap();
        let first = received.recv().await.unwrap().unwrap();
        let DaemonEventPayload::Conversation(ConversationEvent::ItemCompleted {
            item: preview,
            ..
        }) = first.payload
        else {
            panic!("expected completed item");
        };
        assert_eq!(preview.item_id, item.item_id);
        assert_eq!(preview.revision, 23);
        assert_eq!(preview.status, ConversationStatus::Completed);
        assert_eq!(preview.source, Some(original.pin));
        assert!(
            matches!(preview.content, ConversationItemContent::AssistantMessage { text } if text.contains("Preview of") && text.contains("/source"))
        );
        assert!(matches!(
            received.recv().await.unwrap().unwrap().payload,
            DaemonEventPayload::ResyncRequired
        ));
        assert!(
            matches!(received.recv().await.unwrap().unwrap().payload, DaemonEventPayload::Conversation(ConversationEvent::TurnStarted { turn, .. }) if turn.items.len() == 2)
        );
        task.abort();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[test]
    fn memory_search_json_exposes_typed_native_record_and_revision() {
        let claim_id = ClaimId::new();
        let evidence_id = EvidenceId::new();
        let citation = MemoryCitation {
            record: RecordRef::Claim(claim_id),
            revision: 3,
            scope: Scope::Personal,
            temporal: TemporalFacts::observed_at(1),
            evidence_ids: vec![evidence_id],
            evidence: vec![MemoryEvidenceCitation {
                citation: RecallEvidenceCitation {
                    id: evidence_id,
                    revision: 1,
                    class: EvidenceClass::UserAssertion,
                    lifecycle: EvidenceLifecycleTruth::Direct,
                    artifact: None,
                },
                canonical_source: None,
            }],
            text: "prefers oolong tea".to_string(),
            exact_match: true,
            matched_term_count: 2,
        };

        let result = memory_search_result_json(&citation);

        assert_eq!(result["id"], format!("claim:{claim_id}"));
        assert_eq!(result["revision"], 3);
        assert_eq!(result["text"], "prefers oolong tea");
        assert_eq!(result["evidenceIds"][0], evidence_id.to_string());
        assert_eq!(result["evidence"][0]["class"], "UserAssertion");
        assert_eq!(result["evidence"][0]["lifecycle"], "Direct");
    }

    #[test]
    fn memory_http_contract_clamps_recall_and_requires_retract_revision() {
        assert_eq!(memory_recall_limit(None), 10);
        assert_eq!(memory_recall_limit(Some(0)), 1);
        assert_eq!(memory_recall_limit(Some(500)), 25);

        let request: MemoryRetractRequest =
            serde_json::from_value(json!({"expectedRevision": 7})).unwrap();
        assert_eq!(request.expected_revision, 7);
        assert!(serde_json::from_value::<MemoryRetractRequest>(json!({})).is_err());
    }

    #[tokio::test]
    async fn dropped_sse_receiver_does_not_cancel_the_turn() {
        let (events, subscriber) = tokio::sync::broadcast::channel(8);
        let (client_tx, client_rx) = tokio::sync::mpsc::channel(1);
        drop(client_rx);

        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed_by_turn = completed.clone();
        let events_from_turn = events.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let turn = async move {
            let _ = events_from_turn.send(AgentEvent::TextDelta {
                delta: "started".to_string(),
            });
            let _ = started_tx.send(());
            finish_rx.await.unwrap();
            completed_by_turn.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = events_from_turn.send(AgentEvent::Done {
                stop_reason: crate::llm::types::StopReason::Stop,
                usage: Default::default(),
            });
            Ok(())
        };

        let task = tokio::spawn(drive_chat_sse(
            turn,
            subscriber,
            client_tx,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            "request",
            "session",
            None,
            None,
        ));
        started_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !task.is_finished(),
            "dropping the SSE receiver must not drop the turn future"
        );

        finish_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(completed.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn full_sse_queue_applies_backpressure_without_losing_events() {
        let (events, subscriber) = tokio::sync::broadcast::channel(8);
        let (client_tx, mut client_rx) = tokio::sync::mpsc::channel(1);
        client_tx
            .try_send(Ok(Event::default().data("already full")))
            .unwrap();
        let drain = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            while client_rx.recv().await.is_some() {}
        });
        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed_by_turn = completed.clone();
        let events_from_turn = events.clone();
        let turn = async move {
            let _ = events_from_turn.send(AgentEvent::TextDelta {
                delta: "must be dropped without blocking".to_string(),
            });
            completed_by_turn.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = events_from_turn.send(AgentEvent::Done {
                stop_reason: crate::llm::types::StopReason::Stop,
                usage: Default::default(),
            });
            Ok(())
        };

        tokio::time::timeout(
            Duration::from_secs(1),
            drive_chat_sse(
                turn,
                subscriber,
                client_tx,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                "request",
                "session",
                None,
                None,
            ),
        )
        .await
        .expect("the turn should resume after the client drains backpressure");
        drain.await.unwrap();
        assert!(completed.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_cancel_handler_accepts_an_existing_session() {
        let temp = tempfile::tempdir().unwrap();
        let paths =
            crate::memory::paths::RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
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
        let runtime = Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let session = runtime.create_session("cancel-me").await.unwrap();
        assert!(!session.cancel_active_turn());
        let mut prepared = session.prepare_turn("cancel this");
        prepared.bind_request_id("request-1".to_string());
        assert!(session.try_reserve_turn(&prepared));

        let mut wrong_headers = HeaderMap::new();
        wrong_headers.insert(
            DAEMON_REQUEST_ID_HEADER,
            HeaderValue::from_static("request-2"),
        );
        let response = chat_cancel_handler(
            State(runtime.clone()),
            Path("cancel-me".to_string()),
            wrong_headers,
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(!prepared.is_aborted());

        let mut headers = HeaderMap::new();
        headers.insert(
            DAEMON_REQUEST_ID_HEADER,
            HeaderValue::from_static("request-1"),
        );
        let response = chat_cancel_handler(
            State(runtime.clone()),
            Path("cancel-me".to_string()),
            headers.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(prepared.is_aborted());

        let missing =
            chat_cancel_handler(State(runtime.clone()), Path("missing".to_string()), headers).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bootstrap_and_session_snapshots_expose_daemon_owned_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let paths =
            crate::memory::paths::RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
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
        let runtime = Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );

        let response = bootstrap_handler(State(runtime.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[DAEMON_API_VERSION_HEADER]
                .to_str()
                .unwrap(),
            DAEMON_API_VERSION.to_string(),
        );
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        let bootstrap: DaemonBootstrap = serde_json::from_slice(&body).unwrap();
        assert_eq!(bootstrap.data_root, paths.root);
        assert_eq!(bootstrap.default_session_id, "default");
        assert!(!bootstrap.tools.is_empty());

        let response = session_snapshot_handler(
            State(runtime.clone()),
            Path("remote-ui".to_string()),
            Query(SessionPageQuery::default()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        let snapshot: SessionSnapshot = serde_json::from_slice(&body).unwrap();
        assert_eq!(snapshot.session_id, "remote-ui");
        assert!(!snapshot.tools.is_empty());

        let remote = runtime.get_session("remote-ui").await.unwrap();
        let history_guard = remote.try_lock_history().unwrap();
        let response =
            session_clear_handler(State(runtime.clone()), Path("remote-ui".to_string())).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        drop(history_guard);

        let response = execute_tool_handler(
            State(runtime.clone()),
            Json(ToolExecuteRequest {
                operation_id: "direct-read-1".to_string(),
                session_id: "default".to_string(),
                tool: "read".to_string(),
                input: json!({ "path": "Cargo.toml" }),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let calls = runtime.store.list_recent_tool_calls(1).await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].session_id, "default");
        assert_eq!(calls[0].status, "completed");
        let response = execute_tool_handler(
            State(runtime.clone()),
            Json(ToolExecuteRequest {
                operation_id: "direct-read-1".to_string(),
                session_id: "default".to_string(),
                tool: "read".to_string(),
                input: json!({ "path": "Cargo.toml" }),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            runtime.store.list_recent_tool_calls(2).await.unwrap().len(),
            1
        );
        let concurrent_request = ToolExecuteRequest {
            operation_id: "direct-read-2".to_string(),
            session_id: "default".to_string(),
            tool: "read".to_string(),
            input: json!({ "path": "Cargo.toml" }),
        };
        let (first, second) = tokio::join!(
            execute_tool_handler(State(runtime.clone()), Json(concurrent_request.clone())),
            execute_tool_handler(State(runtime.clone()), Json(concurrent_request)),
        );
        assert!([first.status(), second.status()]
            .iter()
            .all(|status| *status == StatusCode::OK || *status == StatusCode::CONFLICT));
        assert_eq!(
            runtime.store.list_recent_tool_calls(3).await.unwrap().len(),
            2
        );

        let (original_call, original_result) = runtime
            .context
            .call(
                runtime
                    .context
                    .access(None, mmdb::native_memory::Actor::System),
                |store| store.tool_history("default", "direct-read-1"),
            )
            .await
            .unwrap();
        let original_call = original_call.expect("direct call must have an MMDB original");
        let original_result = original_result.expect("direct result must have an MMDB original");
        let call: AgentEvent =
            serde_json::from_value(runtime.context.read_json(&original_call).await.unwrap())
                .unwrap();
        assert!(
            matches!(call, AgentEvent::ToolStart { tool_call_id, .. } if tool_call_id == "direct-read-1")
        );
        let result: AgentEvent =
            serde_json::from_value(runtime.context.read_json(&original_result).await.unwrap())
                .unwrap();
        assert!(matches!(result, AgentEvent::ToolEnd { success: true, .. }));

        if runtime
            .feature_snapshot()
            .contains_feature_id(crate::features::PROCESS_SHELL)
        {
            let effect_file = temp.path().join("command-effects.txt");
            let command = format!("printf x >> '{}'", effect_file.display());
            let direct = ToolExecuteRequest {
                operation_id: "direct-effect-once".into(),
                session_id: "default".into(),
                tool: "shell".into(),
                input: json!({"command": command}),
            };
            assert_eq!(
                execute_tool_handler(State(runtime.clone()), Json(direct.clone()))
                    .await
                    .status(),
                StatusCode::OK
            );
            let session_command = crate::daemon::protocol::SessionCommandRequest {
                operation_id: "session-effect-once".into(),
                command: crate::daemon::protocol::SessionCommand::Shell {
                    input: format!("!{command}"),
                },
            };
            assert_eq!(
                session_command_handler(
                    State(runtime.clone()),
                    Path("default".into()),
                    Json(session_command.clone())
                )
                .await
                .status(),
                StatusCode::OK
            );
            assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "xx");
            assert_eq!(
                session_clear_handler(State(runtime.clone()), Path("default".into()))
                    .await
                    .status(),
                StatusCode::OK
            );
            assert_eq!(
                execute_tool_handler(State(runtime.clone()), Json(direct))
                    .await
                    .status(),
                StatusCode::CONFLICT
            );
            assert_eq!(
                session_command_handler(
                    State(runtime.clone()),
                    Path("default".into()),
                    Json(session_command)
                )
                .await
                .status(),
                StatusCode::CONFLICT
            );
            assert_eq!(
                std::fs::read_to_string(&effect_file).unwrap(),
                "xx",
                "clearing context must never rerun external effects"
            );
        } else {
            let response = execute_tool_handler(
                State(runtime.clone()),
                Json(ToolExecuteRequest {
                    operation_id: "disabled-shell".into(),
                    session_id: "default".into(),
                    tool: "shell".into(),
                    input: json!({"command": "exit 0"}),
                }),
            )
            .await;
            let body = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let result: ToolExecuteResponse = serde_json::from_slice(&body).unwrap();
            assert!(!result.result.success);
            assert_eq!(
                result.result.outcome,
                crate::tools::types::ToolOutcome::RejectedBeforeDispatch
            );
            assert!(runtime
                .store
                .get_tool_call("disabled-shell")
                .await
                .unwrap()
                .is_none());
        }

        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn operator_handler_executes_without_reopening_owned_stores() {
        let temp = tempfile::tempdir().unwrap();
        let paths =
            crate::memory::paths::RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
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
        let runtime = Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let operation_id = mmdb::native_memory::OperationId::new();
        let request =
            MemoryOperatorRequestV1::from_application(&OperatorMemoryCommand::RememberUserClaim {
                operation_id,
                domain: crate::memory::system::UserClaimDomain::Preference,
                evidence_text: "I prefer oolong".to_string(),
                proposition: "The owner prefers oolong".to_string(),
                observed_at_ms: operation_id.0.timestamp_ms() as i64,
            })
            .unwrap();
        let response = memory_operator_handler(State(runtime.clone()), Json(request)).await;
        let memory_enabled = runtime
            .feature_snapshot()
            .contains_feature_id(crate::features::KNOWLEDGE_MEMORY);
        assert_eq!(
            response.status(),
            if memory_enabled {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            }
        );
        let body = axum::body::to_bytes(response.into_body(), MAX_MEMORY_OPERATOR_JSON_BYTES)
            .await
            .unwrap();
        let response: MemoryOperatorResponseV1 = serde_json::from_slice(&body).unwrap();
        if memory_enabled {
            assert!(matches!(
                response.into_application().unwrap(),
                MemoryResponse::Remembered { .. }
            ));
        } else {
            assert!(response
                .into_application()
                .err()
                .expect("memory must be unavailable")
                .to_string()
                .contains("not available in this bundle"));
        }
        runtime
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn privileged_memory_http_requires_capability_before_limits_and_ignores_forwarded_ip() {
        let temp = tempfile::tempdir().unwrap();
        let paths =
            crate::memory::paths::RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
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
        let runtime = Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let capability = "a".repeat(64);
        let server = ChatServer::start(runtime.clone(), 0, None, capability.clone(), shutdown_rx)
            .await
            .unwrap();
        let client = reqwest::Client::new();
        let operator_url = format!("http://127.0.0.1:{}/memory/operator", server.port);
        let bootstrap_url = format!("http://127.0.0.1:{}/v1/bootstrap", server.port);

        assert_eq!(
            client.get(&bootstrap_url).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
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
            client
                .get(&bootstrap_url)
                .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability)
                .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        for route in [
            "/context/read",
            "/context/actions/bind",
            "/graph/runs/unknown/constraints",
        ] {
            let denied = client
                .post(format!("http://127.0.0.1:{}{route}", server.port))
                .json(&serde_json::json!({}))
                .send()
                .await
                .unwrap();
            assert_eq!(
                denied.status(),
                reqwest::StatusCode::UNAUTHORIZED,
                "{route}"
            );
        }
        let context_run = crate::runtime::run::RunContext::chat(
            "http-history",
            runtime.default_session().feature_snapshot(),
        );
        let payload = serde_json::json!({"text":"完整原文".repeat(6000)});
        let original = runtime
            .context
            .append(
                &context_run,
                "http-original".into(),
                mmdb::context::HistoryKind::Notice,
                payload.clone(),
            )
            .await
            .unwrap();
        let expected = serde_json::to_vec(&payload).unwrap();
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let page = crate::daemon::client::post_context_read(
                server.port,
                None,
                &capability,
                &crate::runtime::context::ContextReadRequest::Source {
                    session: "http-history".into(),
                    sequence: original.history_sequence.unwrap(),
                    offset,
                    limit: 8192,
                },
            )
            .await
            .unwrap();
            let page: crate::runtime::context::ContextSourcePage =
                serde_json::from_value(page).unwrap();
            assert_eq!(page.pin, original.pin);
            bytes.extend(page.page.bytes);
            match page.page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(bytes, expected);

        if runtime.graph_engine_if_available().is_some() {
            let graph: crate::runtime::graph::model::GraphDefinition = serde_json::from_value(json!({
                "graphId":"http-constraint-plan", "entryNodeId":"ready", "terminalNodeIds":["ready"],
                "nodes":[{"nodeId":"ready", "kind":"guard", "predicate":{"op":"truthy", "value":{"source":"literal","value":true}}}]
            })).unwrap();
            let run = runtime
                .graph_engine()
                .unwrap()
                .create_run(crate::runtime::graph::GraphRunRequest::new(
                    "http-constraints",
                    graph,
                    json!({}),
                ))
                .await
                .unwrap();
            let updated = crate::daemon::client::post_graph_constraints(
                server.port,
                None,
                &capability,
                &run.run_id,
                0,
                &["read only".into()],
            )
            .await
            .unwrap();
            assert_eq!(updated.context.constraint_revision, 1);
            assert_eq!(updated.context.constraints, vec!["read only"]);
            assert!(crate::daemon::client::post_graph_constraints(
                server.port,
                None,
                &capability,
                &run.run_id,
                0,
                &["stale replacement".into()]
            )
            .await
            .is_err());
            let retained = runtime
                .graph_engine()
                .unwrap()
                .store()
                .get_run(&run.run_id)
                .unwrap()
                .unwrap()
                .value;
            assert_eq!(retained.context.constraints, vec!["read only"]);
        } else {
            assert!(runtime
                .graph_engine()
                .err()
                .expect("graph must be absent")
                .to_string()
                .contains("not available"));
        }

        // Send only the headers for a declared-oversized body. Authentication
        // must answer before waiting for or buffering any of those bytes.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut unauthenticated = tokio::net::TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap();
        unauthenticated
            .write_all(
                format!(
                    "POST /memory/operator HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    MAX_MEMORY_OPERATOR_JSON_BYTES + 1
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut unauthorized_response = [0_u8; 1024];
        let response_len = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            unauthenticated.read(&mut unauthorized_response),
        )
        .await
        .expect("authentication waited for the oversized request body")
        .unwrap();
        assert!(
            String::from_utf8_lossy(&unauthorized_response[..response_len])
                .starts_with("HTTP/1.1 401")
        );

        let unauthenticated_search = client
            .get(format!(
                "http://127.0.0.1:{}/memory/search?query=private",
                server.port
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauthenticated_search.status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        let unauthenticated_retract = client
            .post(format!(
                "http://127.0.0.1:{}/memory/not-a-record/retract?expectedRevision=1",
                server.port
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauthenticated_retract.status(),
            reqwest::StatusCode::UNAUTHORIZED
        );

        let command =
            MemoryOperatorRequestV1::from_application(&OperatorMemoryCommand::ListProposals {
                queue: crate::memory::system::ProposalQueue::All,
                limit: 1,
            })
            .unwrap();
        let wrong = client
            .post(&operator_url)
            .header(MEMORY_OPERATOR_CAPABILITY_HEADER, "wrong-capability")
            .json(&command)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);
        let accepted = client
            .post(&operator_url)
            .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability)
            .json(&command)
            .send()
            .await
            .unwrap();
        if runtime
            .feature_snapshot()
            .contains_feature_id(crate::features::KNOWLEDGE_MEMORY)
        {
            assert_eq!(accepted.status(), reqwest::StatusCode::OK);

            let create_operation = mmdb::native_memory::OperationId::new();
            let created = crate::daemon::client::post_memory_operator(
                server.port,
                None,
                &capability,
                &OperatorMemoryCommand::CreateArtifactCollection {
                    operation_id: create_operation,
                    label: "stream test".to_string(),
                },
            )
            .await
            .unwrap();
            let MemoryResponse::ArtifactCollectionCreated {
                receipt: collection,
            } = created
            else {
                panic!("expected artifact collection response")
            };
            let input = temp.path().join("snapshot.input");
            let exact = b"streamed exact artifact bytes";
            std::fs::write(&input, exact).unwrap();
            let incompatible_operation = mmdb::native_memory::OperationId::new();
            let incompatible_upload = client
                .post(format!(
                    "http://127.0.0.1:{}/memory/artifacts/snapshots",
                    server.port
                ))
                .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability)
                .header(MEMORY_API_VERSION_HEADER, "miumiu.memory-operator.v2")
                .header(MEMORY_REQUEST_ID_HEADER, uuid::Uuid::new_v4().to_string())
                .header(
                    MEMORY_OPERATION_ID_HEADER,
                    incompatible_operation.to_string(),
                )
                .header(
                    MEMORY_COLLECTION_ID_HEADER,
                    crate::runtime::memory_record::record_ref_label(
                        mmdb::native_memory::RecordRef::ArtifactCollection(collection.id),
                    ),
                )
                .header(
                    MEMORY_EXPECTED_REVISION_HEADER,
                    collection.availability_revision,
                )
                .header(
                    MEMORY_OBSERVED_AT_HEADER,
                    incompatible_operation.0.timestamp_ms(),
                )
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(exact.to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(
                incompatible_upload.status(),
                reqwest::StatusCode::BAD_REQUEST
            );
            let import_operation = mmdb::native_memory::OperationId::new();
            let imported = crate::daemon::client::post_artifact_snapshot(
                server.port,
                None,
                &capability,
                import_operation,
                collection.id,
                collection.availability_revision,
                import_operation.0.timestamp_ms() as i64,
                "application/octet-stream",
                &input,
            )
            .await
            .unwrap();
            let MemoryResponse::ArtifactSnapshotImported { receipt: snapshot } = imported else {
                panic!("expected artifact snapshot response")
            };
            let output = temp.path().join("snapshot.output");
            let downloaded = crate::daemon::client::download_artifact_snapshot(
                server.port,
                None,
                &capability,
                snapshot.id,
                &output,
            )
            .await
            .unwrap();
            assert_eq!(downloaded.byte_len, exact.len() as u64);
            assert_eq!(std::fs::read(&output).unwrap(), exact);
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&output).unwrap().permissions().mode() & 0o777,
                0o600
            );
        } else {
            assert_eq!(accepted.status(), reqwest::StatusCode::CONFLICT);
            let response: MemoryOperatorResponseV1 = accepted.json().await.unwrap();
            assert!(response
                .into_application()
                .err()
                .expect("memory must be unavailable")
                .to_string()
                .contains("not available in this bundle"));
        }

        let chat_bucket_url = format!("http://127.0.0.1:{}/chat/not-a-route", server.port);
        for index in 0..30 {
            let response = client
                .get(&chat_bucket_url)
                .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
                .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability)
                .header("x-forwarded-for", format!("198.51.100.{index}"))
                .send()
                .await
                .unwrap();
            assert_ne!(response.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
        }
        let limited = client
            .get(&chat_bucket_url)
            .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
            .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability)
            .header("x-forwarded-for", "203.0.113.250")
            .send()
            .await
            .unwrap();
        assert_eq!(limited.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

        shutdown_tx.send(true).unwrap();
        server
            .wait_for_shutdown(Duration::from_secs(5))
            .await
            .unwrap();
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

        let error = server
            .wait_for_shutdown(Duration::from_millis(1))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("was aborted"));
        assert!(aborted.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn graph_limits_reject_zero_and_oversized_values() {
        assert_eq!(
            bounded_limit("limit", None, 20, 100).unwrap(),
            DEFAULT_GRAPH_LIST_LIMIT
        );
        assert!(bounded_limit("limit", Some(0), 20, 100)
            .unwrap_err()
            .contains("at least 1"));
        assert!(bounded_limit("limit", Some(101), 20, 100)
            .unwrap_err()
            .contains("must not exceed 100"));
        assert!(validate_json_object("inputs", &json!({})).is_ok());
        assert_eq!(
            validate_json_object("inputs", &json!([])).unwrap_err(),
            "inputs must be a JSON object"
        );
    }

    #[test]
    fn public_graph_json_redacts_credentials_and_sanitizes_errors() {
        let value = json!({
            "inputs": {
                "apiKey": "sk-example-secret",
                "nested": { "authorization": "Bearer token-value" },
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "apiKey": {
                        "type": "string",
                        "default": "sk-example-secret",
                    },
                },
            },
            "error": "provider failed at /Users/example/config with Bearer token-value",
        });

        let public = public_json(&value);
        assert_eq!(public["inputs"]["apiKey"], "[REDACTED]");
        assert_eq!(public["inputs"]["nested"]["authorization"], "[REDACTED]");
        assert!(!public["error"].as_str().unwrap().contains("/Users"));
        assert!(!public["error"].as_str().unwrap().contains("token-value"));
        assert_eq!(
            public["inputSchema"]["properties"]["apiKey"]["type"],
            "string"
        );
        assert_eq!(
            public["inputSchema"]["properties"]["apiKey"]["writeOnly"],
            true
        );
        assert!(public["inputSchema"]["properties"]["apiKey"]
            .get("default")
            .is_none());
    }

    #[test]
    fn effect_resolution_payload_is_explicit() {
        let committed: EffectResolutionRequest = serde_json::from_value(json!({
            "committed": true,
            "output": { "id": "receipt-1" },
            "externalReceiptId": "external-1",
        }))
        .unwrap();
        assert!(committed.committed);
        assert!(committed.output.present);
        assert_eq!(committed.output.value["id"], "receipt-1");
        assert_eq!(committed.external_receipt_id.as_deref(), Some("external-1"));

        let committed_null: EffectResolutionRequest = serde_json::from_value(json!({
            "committed": true,
            "output": null,
        }))
        .unwrap();
        assert!(committed_null.output.present);
        assert!(committed_null.output.value.is_null());

        let not_committed: EffectResolutionRequest = serde_json::from_value(json!({
            "committed": false,
            "retry": true,
        }))
        .unwrap();
        assert!(!not_committed.committed);
        assert!(!not_committed.output.present);
        assert_eq!(not_committed.retry, Some(true));
    }

    #[test]
    fn template_invocation_requires_an_explicit_selector() {
        let active: TemplateInvocationBody = serde_json::from_value(json!({
            "threadId": "thread-1",
            "selector": "active",
            "inputs": {},
        }))
        .unwrap();
        assert_eq!(active.selector, TemplateInvocationSelector::Active);

        let version: TemplateInvocationBody = serde_json::from_value(json!({
            "threadId": "thread-1",
            "selector": "version",
            "version": 3,
            "inputs": {},
        }))
        .unwrap();
        assert_eq!(
            version.selector,
            TemplateInvocationSelector::Version { version: 3 }
        );

        assert!(serde_json::from_value::<TemplateInvocationBody>(json!({
            "threadId": "thread-1",
            "inputs": {},
        }))
        .is_err());
    }

    #[test]
    fn candidate_parameterizations_default_to_required() {
        let parameter: CandidateParameterizationRequest = serde_json::from_value(json!({
            "nodeId": "fetch",
            "targetPointer": "/query",
            "inputPointer": "/query",
        }))
        .unwrap();
        assert!(parameter.required);
    }

    #[test]
    fn template_input_validation_never_echoes_instance_values() {
        let template = WorkflowTemplateVersion {
            origin_template: None,
            validation_reports: Vec::new(),
            schema_version: 1,
            template_id: "safe-template".to_string(),
            version: 1,
            name: "Safe".to_string(),
            description: String::new(),
            intent: "validate inputs".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": { "password": { "type": "integer" } },
                "required": ["password"],
            }),
            state_schema: json!({}),
            output_schema: json!({}),
            graph: crate::runtime::graph::model::GraphDefinition {
                schema_version: 1,
                graph_id: "unused".to_string(),
                entry_node_id: "unused".to_string(),
                terminal_node_ids: vec!["unused".to_string()],
                nodes: Vec::new(),
                edges: Vec::new(),
                limits: Default::default(),
            },
            tool_schema_hashes: BTreeMap::new(),
            origin_candidate_id: "candidate".to_string(),
            origin_run_ids: vec!["run".to_string()],
            content_hash: "unused".to_string(),
            created_at_ts: 1,
            published_at_ts: 1,
        };
        let error = validate_template_inputs(&template, &json!({ "password": "do-not-echo-me" }))
            .unwrap_err();
        assert_eq!(error, "inputs do not match template schema");
        assert!(!error.contains("do-not-echo-me"));
    }

    #[test]
    fn graph_errors_map_not_found_and_conflicts_without_leaking_internals() {
        assert_eq!(
            graph_error_status("unknown graph run: run-1"),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            graph_error_status("candidate revision conflict: expected 2, found 3"),
            StatusCode::CONFLICT
        );
        assert_eq!(
            graph_error_status("graph run is not suspended"),
            StatusCode::CONFLICT
        );
        assert_eq!(
            graph_error_status("dynamic graph planner is not configured"),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_routes_session_metadata_and_workspace_scoping() {
        let (_temp, runtime) = transport_test_runtime().await;
        let project_ws = tempfile::tempdir().unwrap();
        std::fs::write(project_ws.path().join("project-note.md"), "paris map").unwrap();

        let resp = create_project_handler(
            State(runtime.clone()),
            Json(CreateProjectRequest {
                name: "Paris trip".to_string(),
                workspace_root: Some(project_ws.path().to_string_lossy().into_owned()),
                instructions: Some("Suggest walkable cafes".to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let project: crate::runtime::store::ProjectRecord = serde_json::from_slice(&body).unwrap();

        // Empty-body POST /chat/new remains compatible with legacy callers.
        let legacy_resp = chat_new_handler(State(runtime.clone()), axum::body::Bytes::new()).await;
        assert_eq!(legacy_resp.status(), StatusCode::OK);

        // JSON POST /chat/new attaches session to the Project and preserves custom title.
        let scoped_body = axum::body::Bytes::from(
            serde_json::to_vec(&ChatNewRequest {
                project_id: Some(project.id.clone()),
                title: Some("Build a Paris itinerary".to_string()),
            })
            .unwrap(),
        );
        let scoped_resp = chat_new_handler(State(runtime.clone()), scoped_body).await;
        assert_eq!(scoped_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(scoped_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let created_json: Value = serde_json::from_slice(&body).unwrap();
        let scoped_session_id = created_json["sessionId"].as_str().unwrap().to_string();
        assert_eq!(
            created_json["session"]["project_id"].as_str(),
            Some(project.id.as_str())
        );

        // Workspace files query resolves Project's workspaceRoot.
        let files_resp = workspace_files_handler(
            State(runtime.clone()),
            Query(WorkspaceFilesQuery {
                project_id: None,
                session_id: Some(scoped_session_id.clone()),
                query: None,
                limit: None,
            }),
        )
        .await;
        assert_eq!(files_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(files_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let wf: WorkspaceFiles = serde_json::from_slice(&body).unwrap();
        assert_eq!(wf.files, vec!["project-note.md".to_string()]);

        // Direct tool execution honors session's scoped project workspaceRoot.
        let read_resp = execute_tool_handler(
            State(runtime.clone()),
            Json(ToolExecuteRequest {
                operation_id: "proj-read-1".to_string(),
                session_id: scoped_session_id.clone(),
                tool: "read".to_string(),
                input: json!({ "path": "project-note.md" }),
            }),
        )
        .await;
        assert_eq!(read_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(read_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let exec: ToolExecuteResponse = serde_json::from_slice(&body).unwrap();
        assert!(exec.result.success, "expected read in project workspace to succeed: {:?}", exec.result);
        assert_eq!(exec.result.output["content"], "paris map");

        // Prompt contribution includes project workspace & instructions for that session.
        let session = runtime.get_session(&scoped_session_id).await.unwrap();
        let rendered = runtime.prompts().render(
            session.feature_scope(),
            session.feature_snapshot(),
            &miumiu_contracts::prompt::PromptRequest {
                session_id: scoped_session_id.clone(),
            },
        );
        assert!(
            rendered.system.contains("Suggest walkable cafes")
                || rendered
                    .ephemeral
                    .iter()
                    .any(|part| part.contains("Suggest walkable cafes"))
        );

        // PATCH & DELETE session + project clean up cleanly.
        let patch_resp = update_session_handler(
            State(runtime.clone()),
            Path(scoped_session_id.clone()),
            Json(UpdateSessionRequest {
                title: Some(Some("Renamed Paris".to_string())),
                project_id: None,
            }),
        )
        .await;
        assert_eq!(patch_resp.status(), StatusCode::OK);
        let patch_body: crate::runtime::store::ChatSessionSummary = serde_json::from_slice(
            &axum::body::to_bytes(patch_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(patch_body.title, "Renamed Paris");
        assert_eq!(patch_body.project_id.as_deref(), Some(project.id.as_str()));

        let del_proj =
            delete_project_handler(State(runtime.clone()), Path(project.id.clone())).await;
        assert_eq!(del_proj.status(), StatusCode::OK);

        let del_sess =
            delete_session_handler(State(runtime.clone()), Path(scoped_session_id.clone())).await;
        assert_eq!(del_sess.status(), StatusCode::OK);
        let del_sess_again =
            delete_session_handler(State(runtime), Path(scoped_session_id)).await;
        assert_eq!(del_sess_again.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn truncate_from_and_fork_preserve_durable_mmdb_state_across_reload() {
        use mmdb::context::{HistoryKind, MessageStatus};
        let (_temp, runtime) = transport_test_runtime().await;
        let project_resp = create_project_handler(
            State(runtime.clone()),
            Json(CreateProjectRequest {
                name: "Research".to_string(),
                workspace_root: None,
                instructions: None,
            }),
        )
        .await;
        assert_eq!(project_resp.status(), StatusCode::CREATED);
        let proj: crate::runtime::store::ProjectRecord = serde_json::from_slice(
            &axum::body::to_bytes(project_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        let new_resp = chat_new_handler(
            State(runtime.clone()),
            axum::body::Bytes::from(
                serde_json::to_vec(&ChatNewRequest {
                    project_id: Some(proj.id.clone()),
                    title: Some("Paris Plan".to_string()),
                })
                .unwrap(),
            ),
        )
        .await;
        let created: Value = serde_json::from_slice(
            &axum::body::to_bytes(new_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let src_id = created["sessionId"].as_str().unwrap().to_string();

        // Seed 2 completed durable MMDB turns in `src_id` (turn 1 also records a tool call).
        for (idx, (prompt, reply)) in [
            ("Day 1 museums", "Visit the Louvre."),
            ("Day 2 food", "Try Rue Cler cafes."),
        ]
        .iter()
        .enumerate()
        {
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
                .begin_turn(
                    run.clone(),
                    vec![ChatContentPart::text(*prompt)],
                    turn.clone(),
                    None,
                )
                .await
                .unwrap();
            let msg_id = format!("{run_id}:step:0");
            runtime
                .context
                .append(
                    &run,
                    format!("{msg_id}:start"),
                    HistoryKind::AssistantStarted {
                        message_id: msg_id.clone(),
                    },
                    json!({ "turn": 0 }),
                )
                .await
                .unwrap();
            let mut receipt_ids = Vec::new();
            if idx == 0 {
                let call_id = format!("{run_id}:0:call-read-1");
                runtime
                    .context
                    .append(
                        &run,
                        format!("{call_id}:call"),
                        HistoryKind::ToolCall {
                            call_id: call_id.clone(),
                            tool_name: "read".to_string(),
                            message_id: Some(msg_id.clone()),
                        },
                        serde_json::to_value(crate::agent::types::AgentEvent::ToolStart {
                            tool_name: "read".to_string(),
                            tool_call_id: call_id.clone(),
                            arguments: json!({"path":"notes.txt"}),
                            effect_contract: crate::tools::types::ToolEffectContract::read_only(),
                            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                        })
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                runtime
                    .context
                    .append(
                        &run,
                        format!("{call_id}:result"),
                        HistoryKind::ToolResult {
                            call_id: call_id.clone(),
                            outcome: mmdb::context::ToolOutcome::Succeeded,
                        },
                        serde_json::to_value(crate::agent::types::AgentEvent::ToolEnd {
                            tool_name: "read".to_string(),
                            tool_call_id: call_id.clone(),
                            result: "saved places".to_string(),
                            success: true,
                            outcome: crate::tools::types::ToolOutcome::Succeeded,
                            error: None,
                        })
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                receipt_ids.push(call_id);
            }
            let assistant_msg = if idx == 0 {
                rig_core::completion::Message::Assistant {
                    id: None,
                    content: rig_core::OneOrMany::many(vec![
                        rig_core::completion::AssistantContent::tool_call(
                            "call-read-1",
                            "read",
                            json!({"path":"notes.txt"}),
                        ),
                        rig_core::completion::AssistantContent::text(*reply),
                    ])
                    .unwrap(),
                }
            } else {
                rig_core::completion::Message::assistant(*reply)
            };
            runtime
                .context
                .append(
                    &run,
                    format!("{msg_id}:terminal"),
                    HistoryKind::AssistantTerminal {
                        message_id: msg_id,
                        status: MessageStatus::Completed,
                    },
                    json!({ "message": assistant_msg, "tool_receipt_ids": receipt_ids }),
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
            drop(turn_ctx);
        }

        let turns_before = runtime.context.conversation(&src_id).await.unwrap();
        assert_eq!(turns_before.len(), 2);
        let run1_id = turns_before[0].run_id.clone();
        let run2_id = turns_before[1].run_id.clone();

        // Fork at turn 1 only.
        let fork_resp = fork_session_handler(
            State(runtime.clone()),
            Path(src_id.clone()),
            axum::body::Bytes::from(
                serde_json::to_vec(&ForkSessionRequest {
                    up_to_run_id: Some(run1_id.clone()),
                    title: Some("Branch Louvre".to_string()),
                })
                .unwrap(),
            ),
        )
        .await;
        assert_eq!(fork_resp.status(), StatusCode::CREATED);
        let forked: crate::runtime::store::ChatSessionSummary = serde_json::from_slice(
            &axum::body::to_bytes(fork_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(forked.title, "Branch Louvre");
        assert_eq!(forked.project_id.as_deref(), Some(proj.id.as_str()));

        // Reload forked session from MMDB: 1 visible turn, tool call restored intact!
        let fork_window = runtime
            .context
            .restore_window(&forked.session_id)
            .await
            .unwrap();
        let fork_json = serde_json::to_string(&fork_window).unwrap();
        assert!(fork_json.contains("Day 1 museums"));
        assert!(fork_json.contains("saved places"));
        assert!(fork_json.contains("Visit the Louvre."));
        assert!(!fork_json.contains("Day 2 food"));

        // Truncate source from turn 2 (simulating Edit & Resubmit on turn 2).
        let trunc_resp = session_history_handler(
            State(runtime.clone()),
            Path(src_id.clone()),
            Json(SessionHistoryRequest::TruncateFrom { run_id: run2_id }),
        )
        .await;
        assert_eq!(trunc_resp.status(), StatusCode::OK);
        let trunc_body: SessionHistoryResponse = serde_json::from_slice(
            &axum::body::to_bytes(trunc_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(trunc_body.removed_messages, 1);

        // Verify source snapshot and durable MMDB restore_window omit turn 2 while keeping turn 1!
        let snap_resp = session_snapshot_handler(
            State(runtime.clone()),
            Path(src_id.clone()),
            Query(SessionPageQuery::default()),
        )
        .await;
        let snap: SessionSnapshot = serde_json::from_slice(
            &axum::body::to_bytes(snap_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let visible_turns: Vec<_> = snap
            .conversations
            .iter()
            .filter(|t| {
                t.disposition == crate::runtime::conversation::ConversationDisposition::Visible
            })
            .collect();
        assert_eq!(visible_turns.len(), 1);
        assert_eq!(visible_turns[0].run_id, run1_id);

        let src_window = runtime.context.restore_window(&src_id).await.unwrap();
        let src_json = serde_json::to_string(&src_window).unwrap();
        assert!(src_json.contains("Day 1 museums"));
        assert!(!src_json.contains("Day 2 food"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_attachments_validate_and_persist_user_message_metadata() {
        use crate::daemon::client::{ChatResponse, ChatSubmission};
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

        let created = server
            .client
            .create_session_in_project(None, Some("Attachments Test".to_string()))
            .await
            .unwrap();

        // Missing path should be rejected with 400.
        let mut bad_sub = ChatSubmission::new("check".into(), "check".into());
        bad_sub.attachments.push(crate::runtime::conversation::AttachmentRef {
            path: ws.join("does-not-exist.pdf").to_string_lossy().into_owned(),
            name: String::new(),
            mime_type: None,
            size_bytes: None,
            is_image: false,
        });
        let err = match server.client.submit_chat(&created.session_id, &bad_sub).await {
            Ok(_) => panic!("expected 400 error for missing attachment"),
            Err(error) => error.to_string(),
        };
        assert!(err.contains("400"));

        // Valid PDF + PNG attachments succeed even with empty text.
        let mut sub = ChatSubmission::new(String::new(), String::new());
        sub.attachments.push(crate::runtime::conversation::AttachmentRef {
            path: pdf_path.to_string_lossy().into_owned(),
            name: String::new(),
            mime_type: None,
            size_bytes: None,
            is_image: false,
        });
        sub.attachments.push(crate::runtime::conversation::AttachmentRef {
            path: img_path.to_string_lossy().into_owned(),
            name: String::new(),
            mime_type: None,
            size_bytes: None,
            is_image: true,
        });
        match server
            .client
            .submit_chat(&created.session_id, &sub)
            .await
            .unwrap()
        {
            ChatResponse::Stream { mut events, .. } => {
                tokio::time::timeout(Duration::from_secs(15), async {
                    while events.recv().await.is_some() {}
                })
                .await
                .unwrap();
                events.shutdown().await;
            }
            ChatResponse::Existing(_) => panic!("expected live stream"),
        }

        let snap = server.client.session(&created.session_id).await.unwrap();
        let turn = &snap.conversations[0];
        assert!(turn.elapsed_ms.is_some());
        match &turn.items[0].content {
            crate::runtime::conversation::ConversationItemContent::UserMessage {
                text,
                attachments,
            } => {
                assert_eq!(text, "");
                assert_eq!(attachments.len(), 2);
                assert_eq!(attachments[0].name, "itinerary.pdf");
                assert_eq!(attachments[0].mime_type.as_deref(), Some("application/pdf"));
                assert!(!attachments[0].is_image);
                assert_eq!(attachments[1].name, "map.png");
                assert_eq!(attachments[1].mime_type.as_deref(), Some("image/png"));
                assert!(attachments[1].is_image);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_get_and_post_mask_keys_validate_and_preserve_existing_secret() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let config_path = std::path::PathBuf::from(&runtime.paths().config);
        let mut disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        disk["llm"]["providers"]["openai"]["apiKey"] = serde_json::json!("sk-secret-key-9876");
        std::fs::write(&config_path, serde_json::to_string_pretty(&disk).unwrap()).unwrap();

        let initial = server.client.get_settings().await.unwrap();
        assert_eq!(initial.appearance, "system");
        let openai = initial
            .providers
            .iter()
            .find(|p| p.id == "openai")
            .expect("openai provider view");
        assert!(openai.has_api_key);
        assert_eq!(openai.api_key_masked.as_deref(), Some("••••9876"));
        let serialized_initial = serde_json::to_string(&initial).unwrap();
        assert!(!serialized_initial.contains("sk-secret-key-9876"));

        // Updating only appearance requires no restart and preserves apiKey + 0600 permissions.
        let res = server
            .client
            .update_settings(&UpdateSettingsRequest {
                appearance: Some("dark".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(res.saved);
        assert!(!res.restart_required);
        assert_eq!(res.settings.appearance, "dark");
        let raw_after = std::fs::read_to_string(&config_path).unwrap();
        assert!(raw_after.contains("sk-secret-key-9876"));
        let mode = std::fs::metadata(&config_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Invalid appearance returns 400 and leaves file intact.
        let err = server
            .client
            .update_settings(&UpdateSettingsRequest {
                appearance: Some("neon".to_string()),
                ..Default::default()
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("400"));
        let refreshed = server.client.get_settings().await.unwrap();
        assert_eq!(refreshed.appearance, "dark");

        // Updating baseUrl hot-reloads without restart and omits plaintext secret from response.
        let mut patches = std::collections::HashMap::new();
        patches.insert(
            "openai".to_string(),
            crate::daemon::protocol::ProviderSettingsPatch {
                base_url: Some(Some("https://example.invalid/v1".to_string())),
                ..Default::default()
            },
        );
        let res2 = server
            .client
            .update_settings(&UpdateSettingsRequest {
                providers: patches,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!res2.restart_required);
        assert_eq!(
            runtime
                .llm_registry
                .provider(crate::llm::types::ProviderId::OpenAi)
                .unwrap()
                .base_url
                .as_deref(),
            Some("https://example.invalid/v1")
        );
        let openai2 = res2
            .settings
            .providers
            .iter()
            .find(|p| p.id == "openai")
            .unwrap();
        assert_eq!(
            openai2.base_url.as_deref(),
            Some("https://example.invalid/v1")
        );
        assert_eq!(openai2.api_key_masked.as_deref(), Some("••••9876"));

        // Changing workspaceRoot marks restartRequired.
        let next_ws = _temp.path().join("other-ws");
        std::fs::create_dir_all(&next_ws).unwrap();
        let res3 = server
            .client
            .update_settings(&UpdateSettingsRequest {
                workspace_root: Some(Some(next_ws.to_string_lossy().into_owned())),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(res3.restart_required);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn skipped_setup_runtime_starts_and_configures_provider_live_via_settings() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::memory::paths::RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        crate::daemon::setup::persist_skip_setup(&paths).unwrap();
        assert!(crate::daemon::setup::runtime_configuration_ready(&paths));

        let runtime = Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;

        let status: crate::daemon::protocol::ControlStatus =
            server.client.get_json("/v1/setup/status", &[]).await.unwrap();
        assert!(!status.needs_setup);

        let bootstrap = server.client.bootstrap().await.unwrap();
        assert!(bootstrap.chat_route.is_none());

        let mut patches = std::collections::HashMap::new();
        patches.insert(
            "openrouter".to_string(),
            crate::daemon::protocol::ProviderSettingsPatch {
                api_key: Some("sk-live-configured-1234".to_string()),
                ..Default::default()
            },
        );
        let res = server
            .client
            .update_settings(&UpdateSettingsRequest {
                providers: patches,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(res.saved);
        assert!(!res.restart_required);
        let expected_model =
            crate::transport::setup::default_model_for(crate::llm::types::ProviderId::OpenRouter);
        let route = res.settings.chat_route.expect("auto-populated chat route");
        assert_eq!(route.provider, "openrouter");
        assert_eq!(route.model, expected_model);

        let bootstrap_after = server.client.bootstrap().await.unwrap();
        let active_route = bootstrap_after.chat_route.expect("live chatRoute");
        assert_eq!(active_route.provider, "openrouter");
        assert_eq!(active_route.model, expected_model);
        let openrouter_summary = bootstrap_after
            .providers
            .iter()
            .find(|p| p.id == crate::llm::types::ProviderId::OpenRouter)
            .expect("openrouter summary");
        assert!(openrouter_summary.authenticated);
        assert!(bootstrap_after
            .models
            .iter()
            .any(|m| m.info.provider == crate::llm::types::ProviderId::OpenRouter && m.selectable));

        // Re-posting /v1/setup/skip on an already-configured running daemon must be an idempotent no-op.
        let skip_again: crate::daemon::protocol::SetupResponse =
            server.client.post_json("/v1/setup/skip", &json!({})).await.unwrap();
        assert!(skip_again.saved);
        assert!(!skip_again.restart_required);
        let bootstrap_still_configured = server.client.bootstrap().await.unwrap();
        let kept_route = bootstrap_still_configured
            .chat_route
            .expect("route must remain intact after skip on configured daemon");
        assert_eq!(kept_route.provider, "openrouter");
        assert_eq!(kept_route.model, expected_model);

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[test]
    fn apply_chat_route_update_preserves_independent_routes_and_only_adjusts_trust_broken_memory_routes(
    ) {
        use crate::daemon::protocol::ModelRouteRequest;
        use crate::llm::types::ReasoningEffort;

        // 1. Empty routing initializes all four required task routes.
        let mut empty_val = json!({});
        let empty_llm = empty_val.as_object_mut().unwrap();
        apply_chat_route_update(
            empty_llm,
            false,
            &ModelRouteRequest {
                provider: "openai".into(),
                model: "gpt-4o".into(),
                reasoning_effort: Some(ReasoningEffort::Medium),
            },
        )
        .unwrap();
        assert_eq!(empty_llm["routing"]["chat"]["model"], "gpt-4o");
        assert_eq!(empty_llm["routing"]["chat"]["reasoningEffort"], "medium");
        assert_eq!(empty_llm["routing"]["general"]["provider"], "openai");
        assert_eq!(empty_llm["routing"]["general"]["model"], "gpt-4o");
        assert_eq!(empty_llm["routing"]["memory_dream"]["model"], "gpt-4o");
        assert_eq!(empty_llm["routing"]["memory_lawyer"]["model"], "gpt-4o");

        // 2. Same-provider chat update preserves independent models, reasoning settings, and fallbacks.
        let mut same_provider_val = json!({
            "routing": {
                "chat": { "provider": "openai", "model": "gpt-4o" },
                "general": { "provider": "openai", "model": "gpt-4o-mini", "reasoningEffort": "low" },
                "memory_dream": {
                    "provider": "openai",
                    "model": "gpt-4.1-mini",
                    "reasoningEffort": "high",
                    "fallback": { "provider": "openai", "model": "gpt-4o-mini" }
                },
                "memory_lawyer": { "provider": "openai", "model": "gpt-4.1-mini" }
            }
        });
        let same_llm = same_provider_val.as_object_mut().unwrap();
        apply_chat_route_update(
            same_llm,
            true,
            &ModelRouteRequest {
                provider: "openai".into(),
                model: "gpt-5".into(),
                reasoning_effort: None,
            },
        )
        .unwrap();
        assert_eq!(same_llm["routing"]["chat"]["model"], "gpt-5");
        assert_eq!(same_llm["routing"]["general"]["model"], "gpt-4o-mini");
        assert_eq!(same_llm["routing"]["general"]["reasoningEffort"], "low");
        assert_eq!(same_llm["routing"]["memory_dream"]["model"], "gpt-4.1-mini");
        assert_eq!(
            same_llm["routing"]["memory_dream"]["fallback"]["model"],
            "gpt-4o-mini"
        );
        assert_eq!(same_llm["routing"]["memory_lawyer"]["model"], "gpt-4.1-mini");

        // 3. Cross-provider chat update preserves `general` and trusted memory routes,
        // migrates untrusted memory routes, and prunes untrusted fallbacks while keeping primary.
        let mut cross_val = json!({
            "memoryInference": { "trustedProviders": ["openrouter"] },
            "routing": {
                "chat": { "provider": "openai", "model": "gpt-4o" },
                "general": { "provider": "openai", "model": "gpt-4o-mini" },
                "memory_dream": { "provider": "openai", "model": "gpt-4.1-mini" },
                "memory_lawyer": {
                    "provider": "openrouter",
                    "model": "qwen/qwen-2.5-72b",
                    "reasoningEffort": "low",
                    "fallback": { "provider": "openai", "model": "gpt-4o-mini" }
                }
            }
        });
        let cross_llm = cross_val.as_object_mut().unwrap();
        apply_chat_route_update(
            cross_llm,
            true,
            &ModelRouteRequest {
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                reasoning_effort: None,
            },
        )
        .unwrap();
        assert_eq!(cross_llm["routing"]["chat"]["provider"], "anthropic");
        assert_eq!(cross_llm["routing"]["general"]["provider"], "openai");
        assert_eq!(cross_llm["routing"]["general"]["model"], "gpt-4o-mini");
        assert_eq!(cross_llm["routing"]["memory_dream"]["provider"], "anthropic");
        assert_eq!(
            cross_llm["routing"]["memory_dream"]["model"],
            "claude-sonnet-4-6"
        );
        assert_eq!(
            cross_llm["routing"]["memory_lawyer"]["provider"],
            "openrouter"
        );
        assert_eq!(
            cross_llm["routing"]["memory_lawyer"]["model"],
            "qwen/qwen-2.5-72b"
        );
        assert_eq!(cross_llm["routing"]["memory_lawyer"]["reasoningEffort"], "low");
        assert!(cross_llm["routing"]["memory_lawyer"]
            .get("fallback")
            .is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_chat_route_update_preserves_independent_task_routes() {
        let (_temp, runtime) = transport_test_runtime().await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let config_path = std::path::PathBuf::from(&runtime.paths().config);

        let mut disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        disk["llm"]["routing"] = json!({
            "chat": { "provider": "openrouter", "model": "transport-original" },
            "general": { "provider": "openrouter", "model": "general-custom", "reasoningEffort": "low" },
            "memory_dream": {
                "provider": "openrouter",
                "model": "dream-custom",
                "reasoningEffort": "medium",
                "fallback": { "provider": "openrouter", "model": "dream-fallback" }
            },
            "memory_lawyer": { "provider": "openrouter", "model": "lawyer-custom" }
        });
        std::fs::write(&config_path, serde_json::to_string_pretty(&disk).unwrap()).unwrap();

        let res = server
            .client
            .update_settings(&UpdateSettingsRequest {
                chat_route: Some(crate::daemon::protocol::ModelRouteRequest {
                    provider: "openrouter".into(),
                    model: "chat-updated".into(),
                    reasoning_effort: None,
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(res.saved);
        assert!(!res.restart_required);
        let chat_route = res.settings.chat_route.expect("updated chatRoute");
        assert_eq!(chat_route.provider, "openrouter");
        assert_eq!(chat_route.model, "chat-updated");

        let saved_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(saved_disk["llm"]["routing"]["chat"]["model"], "chat-updated");
        assert_eq!(saved_disk["llm"]["routing"]["general"]["model"], "general-custom");
        assert_eq!(saved_disk["llm"]["routing"]["general"]["reasoningEffort"], "low");
        assert_eq!(saved_disk["llm"]["routing"]["memory_dream"]["model"], "dream-custom");
        assert_eq!(
            saved_disk["llm"]["routing"]["memory_dream"]["fallback"]["model"],
            "dream-fallback"
        );
        assert_eq!(saved_disk["llm"]["routing"]["memory_lawyer"]["model"], "lawyer-custom");

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }
}
