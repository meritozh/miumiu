use crate::agent::types::AgentEvent;
use crate::llm::types::ChatContentPart;
use crate::memory::retriever::retrieve_memories;
use crate::runtime::chat_runtime::{ChatRuntime, SessionAgent};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

type ChatEventStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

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

async fn health_handler() -> &'static str {
    "ok"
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
            return Json(json!({
                "query": query.q,
                "results": [],
                "error": error.to_string(),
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
        "diagnostics": runtime.workflow_runner.diagnostics(),
    }))
}

async fn workflow_run_handler(
    Path(id): Path<String>,
    State(runtime): State<Arc<ChatRuntime>>,
) -> axum::response::Response {
    match runtime.workflow_runner.run_once(&id).await {
        Ok(run) => Json(json!({ "ok": true, "run": run })).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": error.to_string() })),
        )
            .into_response(),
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
        Ok(runs) => Json(json!({ "workflowId": id, "runs": runs })).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error.to_string() })),
        )
            .into_response(),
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

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let user_parts = match request_parts(body) {
        Ok(parts) => parts,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
        }
    };

    tokio::spawn(async move {
        let mut subscriber = session.agent.subscribe();

        if let Err(error) = session.run_turn_parts(user_parts).await {
            let _ = tx.send(Ok(error_event(error.to_string()))).await;
            return;
        }

        loop {
            match tokio::time::timeout(Duration::from_secs(120), subscriber.recv()).await {
                Ok(Ok(event)) => {
                    let sse_event = match &event {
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
                        } => json_event(
                            "tool_end",
                            json!({
                                "tool_name": tool_name,
                                "tool_call_id": tool_call_id,
                                "result": result,
                                "success": success,
                                "error": error,
                            }),
                        ),
                        AgentEvent::Done { stop_reason } => {
                            let _ = tx.send(Ok(done_event(stop_reason.to_string()))).await;
                            break;
                        }
                        AgentEvent::Error { message } => {
                            let _ = tx.send(Ok(error_event(message.clone()))).await;
                            break;
                        }
                    };
                    if tx.send(Ok(sse_event)).await.is_err() {
                        break;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                    let _ = tx
                        .send(Ok(error_event(format!("dropped {n} events (slow client)"))))
                        .await;
                    break;
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    break;
                }
                Err(_) => {
                    let _ = tx.send(Ok(error_event("timeout"))).await;
                    break;
                }
            }
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let boxed: ChatEventStream = Box::pin(stream);
    Sse::new(boxed).into_response()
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
        runtime: ChatRuntime,
        port: u16,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Self> {
        let runtime = Arc::new(runtime);
        // Multimodal requests may carry base64 image payloads. Keep the cap
        // bounded, but large enough for a few local screenshots.
        const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/chat/new", post(chat_new_handler))
            .route("/chat", post(chat_handler))
            .route("/memory/search", get(memory_search_handler))
            .route("/workflows", get(workflows_handler))
            .route("/workflows/{id}/run", post(workflow_run_handler))
            .route("/workflows/{id}/runs", get(workflow_runs_handler))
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
