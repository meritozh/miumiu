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
    DaemonBootstrap, DaemonEvent, DaemonEventPayload, LimitQuery, ModelRouteRequest, ModelSummary,
    ProviderSummary, RecentLogs, RhaiWorkflowSummary, SessionHistoryRequest,
    SessionHistoryResponse, SessionSnapshot, ToolExecuteRequest, ToolExecuteResponse,
    WorkflowSummary, WorkspaceFiles, DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER,
    DAEMON_REQUEST_ID_HEADER,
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
use axum::routing::{get, post};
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
    let limit = if is_chat { 30 } else { 60 };

    // --- Per-IP check (applies to every non-health endpoint) ---
    let ip_key = format!(
        "{}:ip:{}",
        if is_chat { "chat" } else { "other" },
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
struct AuthState {
    general_token: Option<String>,
    memory_operator_capability: String,
}

fn requires_local_capability(path: &str) -> bool {
    path != "/health"
}

fn requires_daemon_api_version(path: &str) -> bool {
    path.starts_with("/v1/")
        || path.starts_with("/chat")
        || path.starts_with("/graph")
        || path.starts_with("/workflows")
        || path.starts_with("/rhai")
        || matches!(path, "/metrics" | "/reload")
}

/// Require the per-install capability for private control and memory routes,
/// validate versioned control requests, then apply the optional bearer token.
async fn auth_middleware(
    State(auth): State<AuthState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    // The /health endpoint is always accessible so monitoring tools can check
    // liveness without credentials.
    if req.uri().path() == "/health" {
        return Ok(next.run(req).await);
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
    #[serde(default)]
    message: String,
    #[serde(default, rename = "canonicalMessage")]
    canonical_message: Option<String>,
    #[serde(default, rename = "modelMessage")]
    model_message: Option<String>,
    #[serde(default)]
    messages: Vec<IncomingChatMessage>,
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
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct CatalogQuery {
    provider: Option<String>,
}

async fn bootstrap_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    let providers = runtime
        .llm_registry
        .list_providers()
        .into_iter()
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
        .map(|model| {
            let provider = runtime.llm_registry.provider(model.info.provider);
            ModelSummary {
                info: model.info.clone(),
                source: model.source,
                selectable: provider.is_some_and(|entry| entry.enabled && entry.is_authenticated()),
            }
        })
        .collect();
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
        data_root: runtime.paths().root.clone(),
        workspace_root: runtime.workspace_root().to_string_lossy().into_owned(),
        default_session_id: runtime.default_session().session_id().to_string(),
        feature_snapshot: runtime.feature_snapshot().clone(),
        tools: runtime.default_session().agent.tool_definitions(),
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
        HeaderValue::from_static("1"),
    );
    response
}

async fn session_snapshot_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match runtime.try_create_session(&session_id).await {
        Ok(session) => session,
        Err(error) => return graph_operation_error("openSession", &error),
    };
    let conversations = match runtime.store.load_conversation_turns(&session_id).await {
        Ok(turns) => turns,
        Err(error) => return internal_error("loadConversation", &error),
    };
    Json(SessionSnapshot {
        session_id,
        conversations,
        tools: session.agent.tool_definitions(),
    })
    .into_response()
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
    match request {
        SessionHistoryRequest::Undo => {
            let turns = match runtime.store.load_conversation_turns(&session_id).await {
                Ok(turns) => turns,
                Err(error) => return internal_error("loadConversation", &error),
            };
            let Some(turn_index) = turns.iter().rposition(|turn| {
                turn.disposition
                    == crate::runtime::conversation::ConversationDisposition::Visible
                    && turn.run_kind == crate::runtime::run::RunKind::Chat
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
                })
                .into_response();
            };
            let turn = &turns[turn_index];
            let input = turn.items.iter().find_map(|item| match &item.content {
                crate::runtime::conversation::ConversationItemContent::UserMessage { text } => {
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
            let removed = if persisted_turn_id.as_deref() == Some(turn.run_id.as_str())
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
                                    crate::runtime::conversation::ConversationItemContent::UserMessage { text }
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
            })
            .into_response()
        }
        SessionHistoryRequest::Compact { keep_recent } => {
            if keep_recent == 0 || keep_recent > 1_000 {
                return bad_graph_request("keepRecent must be in 1..=1000");
            }
            let original_history = session.agent.snapshot_history_state().await;
            let removed = session.agent.compact_history(keep_recent).await;
            if removed > 0 {
                let messages = session.agent.messages().await;
                let run_id = runtime
                    .store
                    .load_conversation_turns(&session_id)
                    .await
                    .ok()
                    .and_then(|turns| turns.last().map(|turn| turn.run_id.clone()))
                    .unwrap_or_else(|| format!("compact-{}", uuid::Uuid::new_v4()));
                if let Err(error) = runtime
                    .store
                    .persist_session_messages(&session_id, &run_id, &messages)
                    .await
                {
                    session.agent.restore_history_state(original_history).await;
                    return internal_error("persistCompaction", &error);
                }
            }
            Json(SessionHistoryResponse {
                input: None,
                removed_messages: removed,
            })
            .into_response()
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
            let result = crate::tools::types::ToolResult {
                success: false,
                output: Value::Null,
                outcome: crate::tools::types::ToolOutcome::dispatched_failure(call.effect_contract),
                error: Some("tool operation was interrupted before durable completion".to_string()),
            };
            let serialized = match serde_json::to_string(&result) {
                Ok(serialized) => serialized,
                Err(error) => {
                    let error = anyhow::Error::new(error);
                    return internal_error("serializeInterruptedTool", &error);
                }
            };
            if let Err(error) = runtime
                .store
                .record_tool_call_end(
                    &request.operation_id,
                    &serialized,
                    result.outcome,
                    result.error.as_deref(),
                )
                .await
            {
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
        Ok(None) => {}
        Err(error) => return internal_error("loadToolOperation", &error),
    }
    let features = session.feature_snapshot();
    let snapshot = runtime
        .tool_registry
        .snapshot(session.feature_scope(), features);
    let context = ToolInvocationContext::new(session.feature_scope(), features);
    let Some(tool) = snapshot.get(&request.tool) else {
        return Json(ToolExecuteResponse {
            operation_id: request.operation_id,
            result: crate::tools::types::ToolResult {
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
    let operation_id = request.operation_id;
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
    match snapshot
        .execute(&request.tool, &request.input, &context)
        .await
    {
        Ok(result) => {
            let serialized = serde_json::to_string(&result).unwrap_or_default();
            if let Err(error) = runtime
                .store
                .record_tool_call_end(
                    &operation_id,
                    &serialized,
                    result.outcome,
                    result.error.as_deref(),
                )
                .await
            {
                return internal_error("recordToolEnd", &error);
            }
            Json(ToolExecuteResponse {
                operation_id,
                result,
            })
            .into_response()
        }
        Err(error) => {
            let outcome = crate::tools::types::ToolOutcome::dispatched_failure(tool.effect);
            let error_message = error.to_string();
            if let Err(store_error) = runtime
                .store
                .record_tool_call_end(&operation_id, "", outcome, Some(&error_message))
                .await
            {
                tracing::error!("failed to record direct tool failure: {store_error}");
            }
            internal_error("executeTool", &error)
        }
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
    let turns = match runtime.store.list_recent_turns(limit).await {
        Ok(turns) => turns,
        Err(error) => return internal_error("listTurns", &error),
    };
    let tools = match runtime.store.list_recent_tool_calls(limit).await {
        Ok(tools) => tools,
        Err(error) => return internal_error("listToolCalls", &error),
    };
    Json(RecentLogs { turns, tools }).into_response()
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

async fn workspace_files_handler(State(runtime): State<Arc<Runtime>>) -> Response {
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

    let mut files = Vec::new();
    collect(
        runtime.workspace_root(),
        runtime.workspace_root(),
        0,
        &mut files,
    );
    files.sort();
    files.dedup();
    Json(WorkspaceFiles { files }).into_response()
}

async fn set_chat_route_handler(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<ModelRouteRequest>,
) -> Response {
    match runtime
        .llm_registry
        .set_chat_route(&request.provider, &request.model)
    {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(error) => bad_graph_request(error.to_string()),
    }
}

async fn event_stream_handler(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<EventStreamQuery>,
) -> Response {
    let session = match runtime.try_create_session(&query.session_id).await {
        Ok(session) => session,
        Err(error) => {
            return internal_error("openEventSession", &error);
        }
    };
    let mut conversation = session.subscribe_conversation();
    let mut tasks = runtime.task_broker.subscribe();
    let mut sub_agents = runtime.sub_agents.subscribe();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(128);
    let session_guard = session;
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
            loop {
                let payload = tokio::select! {
                    _ = tx.closed() => break,
                    event = conversation.recv() => match event {
                        Ok(event) => DaemonEventPayload::Conversation(event),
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
                };
                sequence = sequence.saturating_add(1);
                let event = DaemonEvent { sequence, payload };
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
    let active_turns = runtime.metrics.active_turns();
    let turns_processed = runtime
        .metrics
        .turns_processed
        .load(std::sync::atomic::Ordering::Relaxed);
    let features = runtime
        .feature_snapshot()
        .grants
        .values()
        .map(|grant| grant.feature.as_str())
        .collect::<Vec<_>>();
    Json(json!({
        "status": "ok",
        "uptimeSecs": runtime.metrics.uptime_secs(),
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
            "active": active_turns,
            "processed": turns_processed,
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

async fn chat_new_handler(State(runtime): State<Arc<Runtime>>) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    match runtime.try_create_session(&id).await {
        Ok(_) => Json(json!({ "ok": true, "sessionId": id })).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "code": "session_capacity",
                "error": sanitize_error(&error),
            })),
        )
            .into_response(),
    }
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
    let user_parts = match request_parts(body) {
        Ok(parts) => parts,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
        }
    };

    let req_id = request_id.clone();
    let sess_id = session_id.clone();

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
    let canonical_parts = if canonical_message.is_empty() {
        user_parts.clone()
    } else {
        vec![ChatContentPart::text(canonical_message)]
    };
    let model_parts = if model_message.is_empty() {
        user_parts
    } else {
        vec![ChatContentPart::text(model_message)]
    };
    let mut prepared = session.prepare_turn_parts(canonical_parts);
    prepared.bind_request_id(request_id.clone());
    if !session.try_reserve_turn(&prepared) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "session already has a pending or active turn" })),
        )
            .into_response();
    }
    let subscriber = prepared.subscribe();
    let abort_handle = prepared.abort_handle();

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
                session.run_prepared_turn(prepared, model_parts),
                subscriber,
                tx,
                abort_handle,
                &req_id,
                &sess_id,
            )
            .await;
        })
        .await;

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let boxed: ChatEventStream = Box::pin(stream);
    let mut response = Sse::new(boxed).into_response();
    if let Ok(value) = axum::http::header::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(
            axum::http::header::HeaderName::from_static(DAEMON_REQUEST_ID_HEADER),
            value,
        );
    }
    response
}

async fn drive_chat_sse<F>(
    turn: F,
    mut subscriber: tokio::sync::broadcast::Receiver<AgentEvent>,
    tx: tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    abort_handle: Arc<std::sync::atomic::AtomicBool>,
    request_id: &str,
    session_id: &str,
) where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    tokio::pin!(turn);
    let mut turn_completed = false;
    let mut terminal_event_seen = false;
    let mut client_connected = true;
    let mut agent_events_open = true;

    loop {
        tokio::select! {
            result = &mut turn, if !turn_completed => {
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
                if terminal_event_seen {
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
                        let sse_event = match &agent_event {
                            AgentEvent::TextDelta { delta } => {
                                Event::default().event("text_delta").data(delta.clone())
                            }
                            AgentEvent::Reasoning { delta } => {
                                Event::default().event("reasoning").data(delta.clone())
                            }
                            AgentEvent::ToolStart {
                                tool_name,
                                tool_call_id,
                                arguments,
                                effect_contract,
                                ..
                            } => json_event(
                                "tool_start",
                                json!({
                                    "tool_name": tool_name,
                                    "tool_call_id": tool_call_id,
                                    "arguments": arguments,
                                    "effect_contract": effect_contract,
                                }),
                            ),
                            AgentEvent::ToolEnd {
                                tool_name,
                                tool_call_id,
                                result,
                                success,
                                outcome,
                                error,
                            } => {
                                let sanitized_error = error.as_deref().map(sanitize_error_str);
                                json_event(
                                    "tool_end",
                                    json!({
                                        "tool_name": tool_name,
                                        "tool_call_id": tool_call_id,
                                        "result": result,
                                        "success": success,
                                        "outcome": outcome,
                                        "error": sanitized_error,
                                    }),
                                )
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
                        abort_handle.store(true, std::sync::atomic::Ordering::SeqCst);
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
}

async fn forward_sse(
    tx: &tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    client_connected: &mut bool,
    event: Event,
) {
    if tx.send(Ok(event)).await.is_err() {
        *client_connected = false;
    }
}

async fn chat_cancel_handler(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(session) = runtime.get_session(&session_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown session {session_id}") })),
        )
            .into_response();
    };
    let request_id = headers
        .get(DAEMON_REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if request_id.is_empty() {
        return bad_graph_request("missing x-miumiu-request-id");
    }
    let cancelling = session.cancel_active_turn_request(request_id);
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "sessionId": session_id,
            "status": if cancelling { "cancelling" } else { "idle" }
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
    Event::default().event("error").data(message.into())
}

fn request_parts(body: ChatRequest) -> Result<Vec<ChatContentPart>, String> {
    if !body.message.is_empty() {
        return Ok(vec![ChatContentPart::text(body.message)]);
    }

    let Some(message) = body
        .messages
        .into_iter()
        .rev()
        .find(|message| message.role == "user")
    else {
        return Err("missing message or user messages".to_string());
    };

    match message.content {
        IncomingChatContent::Text(text) => Ok(vec![ChatContentPart::text(text)]),
        IncomingChatContent::Parts(parts) if parts.is_empty() => {
            Err("user message content parts cannot be empty".to_string())
        }
        IncomingChatContent::Parts(parts) => Ok(parts),
    }
}

impl ChatServer {
    pub async fn start(
        runtime: Arc<Runtime>,
        port: u16,
        auth_token: Option<String>,
        memory_operator_capability: String,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (32..=128).contains(&memory_operator_capability.len())
                && memory_operator_capability
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
            "memory operator capability has an invalid format"
        );
        let rate_limiter = RateLimiter::new(60); // 60-second sliding window

        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/metrics", get(metrics_handler))
            .route("/reload", post(reload_handler))
            .route("/v1/bootstrap", get(bootstrap_handler))
            .route("/v1/events", get(event_stream_handler))
            .route("/v1/sessions/{session_id}", get(session_snapshot_handler))
            .route(
                "/v1/sessions/{session_id}/clear",
                post(session_clear_handler),
            )
            .route(
                "/v1/sessions/{session_id}/history",
                post(session_history_handler),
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
                },
                auth_middleware,
            ))
            .with_state(runtime);

        let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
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
        let session = runtime.create_session("cancel-me").await;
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
            headers,
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(prepared.is_aborted());

        let missing = chat_cancel_handler(
            State(runtime.clone()),
            Path("missing".to_string()),
            HeaderMap::new(),
        )
        .await;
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

        let response =
            session_snapshot_handler(State(runtime.clone()), Path("remote-ui".to_string())).await;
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
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), MAX_MEMORY_OPERATOR_JSON_BYTES)
            .await
            .unwrap();
        let response: MemoryOperatorResponseV1 = serde_json::from_slice(&body).unwrap();
        let response = response.into_application().unwrap();
        assert!(matches!(response, MemoryResponse::Remembered { .. }));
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
}
