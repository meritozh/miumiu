use crate::agent::types::AgentEvent;
use crate::runtime::chat_runtime::{ChatRuntime, SessionAgent};
use axum::extract::State;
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
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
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
    Json(json!({ "ok": true, "session_id": id }))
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
    let message = body.message;

    tokio::spawn(async move {
        let mut subscriber = session.agent.subscribe();

        if let Err(error) = session.run_turn(&message).await {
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
                        AgentEvent::ToolStart {
                            tool_name,
                            tool_call_id,
                        } => json_event(
                            "tool_start",
                            json!({
                                "tool_name": tool_name,
                                "tool_call_id": tool_call_id,
                            }),
                        ),
                        AgentEvent::ToolEnd {
                            tool_name,
                            tool_call_id,
                            result,
                        } => json_event(
                            "tool_end",
                            json!({
                                "tool_name": tool_name,
                                "tool_call_id": tool_call_id,
                                "result": result,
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

impl ChatServer {
    pub async fn start(
        runtime: ChatRuntime,
        port: u16,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Self> {
        let runtime = Arc::new(runtime);
        // Cap request bodies hard. Chat messages above 64 KiB are almost
        // certainly an accident or attack — a runaway prompt loop or someone
        // probing for OOM. The model's own context window is the real limit,
        // not the wire.
        const MAX_BODY_BYTES: usize = 64 * 1024;
        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/chat/new", post(chat_new_handler))
            .route("/chat", post(chat_handler))
            .layer(tower_http::limit::RequestBodyLimitLayer::new(MAX_BODY_BYTES))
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
