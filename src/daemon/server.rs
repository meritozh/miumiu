use crate::agent::types::AgentEvent;
use crate::llm::types::{ChatContentPart, content_parts_text};
use crate::memory::retriever::retrieve_memories;
use crate::runtime::chat_runtime::{ChatRuntime, SessionAgent};
use crate::runtime::memory_context;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

type ChatEventStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

/// How often to send SSE heartbeat comments (seconds). Keeps the connection
/// alive during long model turns or tool executions.
const SSE_HEARTBEAT_INTERVAL_SECS: u64 = 15;
/// Maximum total time (seconds) allowed for one agent turn before the SSE
/// stream is forcibly closed. This bounds resource usage for stuck turns.
const SSE_TURN_TIMEOUT_SECS: u64 = 600; // 10 minutes

/// Maximum request body size in bytes. Multimodal requests may carry base64
/// image payloads, so keep the cap bounded but large enough for screenshots.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Sliding-window rate limiter backed by an in-memory `HashMap` of request
/// timestamps keyed by client identifier (IP address or session ID).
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
        let timestamps = map.entry(key.to_string()).or_default();

        // Drop timestamps that have fallen out of the sliding window.
        timestamps.retain(|&t| now.duration_since(t) < window);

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

/// Extract the best-effort client IP from request headers.
///
/// Checks `X-Forwarded-For` (taking the first entry when comma-separated) and
/// falls back to `"unknown"` for requests without a forwarded-for header.
fn client_ip_from_headers(req: &Request) -> String {
    req.headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Rate-limit middleware.
///
/// * `/health` is exempt (no rate limiting).
/// * `/chat*` endpoints: 30 requests per minute per IP, plus per-session
///   limiting for `POST /chat` (session ID extracted from the JSON body).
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

    let client_ip = client_ip_from_headers(&req);

    // Per-endpoint limit selection.
    let limit = if path.starts_with("/chat") { 30 } else { 60 };

    // --- Per-IP check (applies to every non-health endpoint) ---
    let ip_key = format!("ip:{}", client_ip);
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

    // --- Per-session check for POST /chat ---
    if path == "/chat" {
        let (parts, body) = req.into_parts();
        let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("failed to read /chat body for session rate-limit check: {e}");
                return (
                    StatusCode::BAD_REQUEST,
                    "Failed to read request body",
                )
                    .into_response();
            }
        };

        let session_id: String = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| {
                v.get("sessionId")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "unknown".to_string());

        let session_key = format!("session:{}", session_id);
        if let Err(retry_after) = limiter.check(&session_key, 30) {
            tracing::warn!(
                session_id = %session_id,
                client = %client_ip,
                path = %path,
                limit = 30,
                window_secs = limiter.window_secs,
                "rate limit exceeded (per-session)"
            );
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", retry_after.to_string())],
                "Too Many Requests",
            )
                .into_response();
        }

        // Reconstruct the request so downstream handlers see the full body.
        let req = Request::from_parts(parts, axum::body::Body::from(bytes));
        return next.run(req).await;
    }

    next.run(req).await
}

/// Auth middleware: when a token is configured, require `Authorization: Bearer <token>`.
async fn auth_middleware(
    State(token): State<Option<String>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let Some(expected) = token.as_ref() else {
        // No auth configured — allow all requests.
        return Ok(next.run(req).await);
    };

    // The /health endpoint is always accessible so monitoring tools can check
    // liveness without credentials.
    if req.uri().path() == "/health" {
        return Ok(next.run(req).await);
    }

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
        let client_ip = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown");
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
    let sanitized = regex_lite(&raw);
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
                    if nc == ' ' || nc == '\n' || nc == '\t' || nc == ',' || nc == ')' || nc == ']' {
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
    let sanitized = regex_lite(err);
    if sanitized.is_empty() {
        "internal error".to_string()
    } else {
        sanitized
    }
}

#[derive(Deserialize)]
struct ChatRequest {
    #[serde(default)]
    message: String,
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
struct RunsQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IncomingChatContent {
    Text(String),
    Parts(Vec<ChatContentPart>),
}

pub struct ChatServer {
    pub port: u16,
}

async fn health_handler(State(runtime): State<Arc<ChatRuntime>>) -> Json<Value> {
    let mcp_statuses = runtime.mcp_manager.get_statuses().await;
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
    let turns_processed = runtime.metrics.turns_processed.load(std::sync::atomic::Ordering::Relaxed);
    Json(json!({
        "status": "ok",
        "uptimeSecs": runtime.metrics.uptime_secs(),
        "version": env!("CARGO_PKG_VERSION"),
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

async fn metrics_handler(State(runtime): State<Arc<ChatRuntime>>) -> Json<Value> {
    let snapshot = runtime.metrics.snapshot();
    Json(serde_json::to_value(&snapshot).unwrap_or_else(|_| json!({ "error": "serialization failed" })))
}

async fn reload_handler(State(runtime): State<Arc<ChatRuntime>>) -> axum::response::Response {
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

async fn chat_new_handler(State(runtime): State<Arc<ChatRuntime>>) -> Json<Value> {
    let id = uuid::Uuid::new_v4().to_string();
    runtime.create_session(&id).await;
    Json(json!({ "ok": true, "sessionId": id }))
}

async fn memory_search_handler(
    State(runtime): State<Arc<ChatRuntime>>,
    Query(query): Query<MemorySearchQuery>,
) -> Json<Value> {
    let limit = query.limit.unwrap_or(10);
    let results = match retrieve_memories(runtime.store.as_ref(), &query.q, Some(limit), None).await
    {
        Ok(records) => records
            .iter()
            .map(|record| {
                json!({
                    "id": record.memory_id,
                    "content": record.content,
                    "summary": record.summary,
                    "kind": record.kind.to_string(),
                    "tier": record.tier.to_string(),
                })
            })
            .collect::<Vec<_>>(),
        Err(error) => {
            tracing::error!("/memory/search failed: {error}");
            return Json(json!({
                "query": query.q,
                "results": [],
                "error": sanitize_error(&error),
            }));
        }
    };

    Json(json!({
        "query": query.q,
        "results": results,
    }))
}

async fn workflows_handler(State(runtime): State<Arc<ChatRuntime>>) -> Json<Value> {
    Json(json!({
        "workflows": runtime.workflow_runner.definitions(),
        "rhaiScripts": runtime.workflow_runner.rhai_scripts(),
        "diagnostics": runtime.workflow_runner.diagnostics(),
    }))
}

async fn rhai_run_handler(
    Path(name): Path<String>,
    State(runtime): State<Arc<ChatRuntime>>,
) -> axum::response::Response {
    match runtime.workflow_runner.run_rhai(&name).await {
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
    State(runtime): State<Arc<ChatRuntime>>,
) -> axum::response::Response {
    match runtime.workflow_runner.run_once(&id).await {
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
    State(runtime): State<Arc<ChatRuntime>>,
    Query(query): Query<RunsQuery>,
) -> axum::response::Response {
    match runtime
        .workflow_runner
        .list_runs(&id, query.limit.unwrap_or(20))
        .await
    {
        Ok(runs) => {
            let sanitized_runs: Vec<Value> = runs
                .into_iter()
                .map(|mut r| {
                    if let Some(err) = r.error.take() {
                        r.error = Some(sanitize_error_str(&err));
                    }
                    serde_json::to_value(&r).unwrap_or_else(|_| Value::Null)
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

async fn chat_handler(
    State(runtime): State<Arc<ChatRuntime>>,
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
    let mut user_parts = match request_parts(body) {
        Ok(parts) => parts,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
        }
    };

    // Inject memory context so the daemon path has the same recall capability
    // as CLI and TUI. Build the prefix from the user's text content, then
    // prepend it as a leading text part.
    let user_text = content_parts_text(&user_parts);
    let memory_prefix = memory_context::build_memory_prefix(&runtime.store, &user_text, Some(&runtime.embedding_service)).await;
    let has_memory_context = !memory_prefix.is_empty();
    if has_memory_context {
        user_parts.insert(0, ChatContentPart::text(memory_prefix));
    }

    // Audit: record that memory context was built for this turn.
    runtime
        .store
        .record_audit(
            &session_id,
            Some(&request_id),
            "memory_context_built",
            None,
            Some(serde_json::json!({
                "has_context": has_memory_context,
                "query_preview": &user_text.chars().take(100).collect::<String>(),
            })),
        )
        .await;

    let store = runtime.store.clone();
    let writeback_session = session_id.clone();
    let writeback_text = user_text.clone();
    let embedding_service = runtime.embedding_service.clone();
    let router = runtime.router.clone();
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

    runtime.spawn_tracked(async move {
        // Keep the permit alive for the duration of the turn. It is
        // automatically released when this task exits (via Drop).
        let _permit = _permit;

        tracing::info!(
            request_id = %req_id,
            session_id = %sess_id,
            "starting turn execution"
        );

        let mut subscriber = session.agent.subscribe();

        if let Err(error) = session.run_turn_parts(user_parts).await {
            tracing::error!(
                request_id = %req_id,
                session_id = %sess_id,
                "chat turn failed: {error}"
            );
            let _ = tx
                .send(Ok(error_event(sanitize_error(&error))))
                .await;
            return;
        }

        // Memory writeback: extract notable facts from the user's turn.
        let _ = crate::runtime::memory_writeback::run_writeback(
            &store,
            &writeback_text,
            &writeback_session,
            Some(&embedding_service),
            Some(&router),
        )
        .await;

        // Absolute deadline for the entire turn.
        let turn_deadline =
            tokio::time::Instant::now() + Duration::from_secs(SSE_TURN_TIMEOUT_SECS);

        loop {
            tokio::select! {
                // Overall turn timeout: if the turn takes too long, abort.
                () = tokio::time::sleep_until(turn_deadline) => {
                    tracing::warn!(
                        request_id = %req_id,
                        session_id = %sess_id,
                        "SSE turn timeout after {SSE_TURN_TIMEOUT_SECS}s"
                    );
                    let _ = tx.send(Ok(error_event("turn timeout"))).await;
                    break;
                }
                // Periodic heartbeat to keep the connection alive during long
                // model turns or slow tool executions.
                _ = tokio::time::sleep(Duration::from_secs(SSE_HEARTBEAT_INTERVAL_SECS)) => {
                    // Send an empty-data event as a keepalive. SSE clients
                    // treat events without an event type as no-ops.
                    let _ = tx.send(Ok(Event::default().data(""))).await;
                }
                // Agent event from the broadcast channel.
                event = subscriber.recv() => {
                    match event {
                        Ok(AgentEvent::Done { stop_reason, .. }) => {
                            let _ = tx.send(Ok(done_event(stop_reason.to_string()))).await;
                            tracing::info!(
                                request_id = %req_id,
                                session_id = %sess_id,
                                "turn completed successfully"
                            );
                            break;
                        }
                        Ok(AgentEvent::Error { message }) => {
                            let _ = tx.send(Ok(error_event(sanitize_error_str(&message)))).await;
                            break;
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
                                } => json_event(
                                    "tool_start",
                                    json!({
                                        "tool_name": tool_name,
                                        "tool_call_id": tool_call_id,
                                        "arguments": arguments,
                                    }),
                                ),
                                AgentEvent::ToolEnd {
                                    tool_name,
                                    tool_call_id,
                                    result,
                                    success,
                                    error,
                                } => {
                                    let sanitized_error = error
                                        .as_deref()
                                        .map(sanitize_error_str);
                                    json_event(
                                        "tool_end",
                                        json!({
                                            "tool_name": tool_name,
                                            "tool_call_id": tool_call_id,
                                            "result": result,
                                            "success": success,
                                            "error": sanitized_error,
                                        }),
                                    )
                                }
                                AgentEvent::TurnStart { turn } => json_event(
                                    "turn_start",
                                    json!({ "turn": turn }),
                                ),
                                // Done/Error handled above; this arm is for
                                // any future variants we haven't matched.
                                _ => continue,
                            };
                            if tx.send(Ok(sse_event)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            let _ = tx
                                .send(Ok(error_event(format!("dropped {n} events (slow client)"))))
                                .await;
                            break;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            break;
                        }
                    }
                }
            }
        }
    }).await;

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let boxed: ChatEventStream = Box::pin(stream);
    let mut response = Sse::new(boxed).into_response();
    if let Ok(value) = axum::http::header::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-request-id"),
            value,
        );
    }
    response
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
        runtime: Arc<ChatRuntime>,
        port: u16,
        auth_token: Option<String>,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Self> {
        let rate_limiter = RateLimiter::new(60); // 60-second sliding window

        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/metrics", get(metrics_handler))
            .route("/reload", post(reload_handler))
            .route("/chat/new", post(chat_new_handler))
            .route("/chat", post(chat_handler))
            .route("/memory/search", get(memory_search_handler))
            .route("/workflows", get(workflows_handler))
            .route("/workflows/{id}/run", post(workflow_run_handler))
            .route("/workflows/{id}/runs", get(workflow_runs_handler))
            .route("/rhai/{name}/run", post(rhai_run_handler))
            // Middleware stack (applied bottom-up):
            //   1. RequestBodyLimitLayer  (outermost — enforces body size cap)
            //   2. rate_limit_middleware   (per-IP + per-session rate limiting)
            //   3. auth_middleware         (bearer-token auth)
            //   4. route handlers          (innermost)
            .layer(middleware::from_fn_with_state(
                auth_token,
                auth_middleware,
            ))
            .layer(middleware::from_fn_with_state(
                rate_limiter,
                rate_limit_middleware,
            ))
            .layer(tower_http::limit::RequestBodyLimitLayer::new(
                MAX_BODY_BYTES,
            ))
            .with_state(runtime);

        let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
        tracing::info!("miumiu daemon listening on 127.0.0.1:{port}");

        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown.changed().await;
                })
                .await
            {
                tracing::error!("axum::serve exited with error: {error}");
            }
        });

        Ok(Self { port })
    }
}
