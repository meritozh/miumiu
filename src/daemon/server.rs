use crate::agent::types::AgentEvent;
use crate::runtime::chat_runtime::ChatRuntime;
use axum::extract::State;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::stream::Stream;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub struct ChatServer {
    pub port: u16,
}

async fn health_handler() -> &'static str {
    "ok"
}

async fn chat_new_handler(
    State(runtime): State<Arc<ChatRuntime>>,
) -> Json<serde_json::Value> {
    runtime.agent.reset_history().await;
    Json(serde_json::json!({ "ok": true, "session_id": uuid::Uuid::new_v4().to_string() }))
}

async fn chat_handler(
    State(runtime): State<Arc<ChatRuntime>>,
    Json(body): Json<serde_json::Value>,
) -> Sse<Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>> {
    let message = body["message"].as_str().unwrap_or("").to_string();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);

    tokio::spawn(async move {
        let mut subscriber = runtime.agent.subscribe();

        let prompt_result = runtime.agent.prompt(&message).await;
        if let Err(e) = prompt_result {
            let _ = tx
                .send(Ok(Event::default()
                    .event("error")
                    .data(e.to_string())))
                .await;
            return;
        }

        loop {
            match tokio::time::timeout(Duration::from_secs(120), subscriber.recv()).await {
                Ok(Ok(event)) => {
                    let sse_event = match &event {
                        AgentEvent::TextDelta { delta } => Event::default()
                            .event("text_delta")
                            .data(delta.clone()),
                        AgentEvent::ToolStart { tool_name, tool_call_id } => Event::default()
                            .event("tool_start")
                            .data(serde_json::json!({
                                "tool_name": tool_name,
                                "tool_call_id": tool_call_id,
                            }).to_string()),
                        AgentEvent::ToolEnd { tool_name, tool_call_id, result } => Event::default()
                            .event("tool_end")
                            .data(serde_json::json!({
                                "tool_name": tool_name,
                                "tool_call_id": tool_call_id,
                                "result": result,
                            }).to_string()),
                        AgentEvent::Done { stop_reason } => {
                            let _ = tx
                                .send(Ok(Event::default()
                                    .event("done")
                                    .data(stop_reason.clone())))
                                .await;
                            break;
                        }
                        AgentEvent::Error { message } => {
                            let _ = tx
                                .send(Ok(Event::default()
                                    .event("error")
                                    .data(message.clone())))
                                .await;
                            break;
                        }
                    };
                    if tx.send(Ok(sse_event)).await.is_err() {
                        break;
                    }
                }
                _ => {
                    let _ = tx
                        .send(Ok(Event::default()
                            .event("error")
                            .data("timeout")))
                        .await;
                    break;
                }
            }
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let boxed: Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
        Box::pin(stream);
    Sse::new(boxed)
}

impl ChatServer {
    pub async fn start(
        runtime: ChatRuntime,
        port: u16,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<Self> {
        let runtime = Arc::new(runtime);
        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/chat/new", post(chat_new_handler))
            .route("/chat", post(chat_handler))
            .with_state(runtime);

        let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
        tracing::info!("miumiu daemon listening on 127.0.0.1:{port}");

        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown.changed().await;
                })
                .await
                .unwrap_or_default();
        });

        Ok(Self { port })
    }
}
