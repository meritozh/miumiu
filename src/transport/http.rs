use crate::memory::retriever::retrieve_memories;
use crate::memory::store::MemoryStore;
use crate::transport::session::SessionManager;
use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Clone)]
struct AppState {
    sessions: Arc<RwLock<SessionManager>>,
    store: Arc<MemoryStore>,
}

#[derive(Deserialize)]
struct ChatRequest {
    #[serde(default)]
    message: String,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct MemorySearchQuery {
    #[serde(default)]
    q: String,
    limit: Option<usize>,
}

pub struct HttpTransport {
    port: u16,
    state: AppState,
}

impl HttpTransport {
    pub fn new(sessions: SessionManager, store: Arc<MemoryStore>, port: u16) -> Self {
        Self {
            port,
            state: AppState {
                sessions: Arc::new(RwLock::new(sessions)),
                store,
            },
        }
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/chat", post(chat_handler))
            .route("/memory/search", get(memory_search_handler))
            .with_state(self.state.clone());

        let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{}", self.port)).await?;
        tracing::info!("HTTP transport listening on 127.0.0.1:{}", self.port);
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                tracing::error!("axum::serve exited with error: {error}");
            }
        });
        Ok(())
    }

    pub async fn stop(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn health_handler() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn chat_handler(State(state): State<AppState>, Json(body): Json<ChatRequest>) -> Json<Value> {
    let session_id = body
        .session_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    if body.message.is_empty() {
        return Json(json!({
            "sessionId": session_id,
            "messages": [],
        }));
    }

    let mut sessions = state.sessions.write().await;
    sessions.append_message(&session_id, "user", &body.message);
    let history = sessions.get_history(&session_id);

    Json(json!({
        "sessionId": session_id,
        "messages": history,
    }))
}

async fn memory_search_handler(
    State(state): State<AppState>,
    Query(query): Query<MemorySearchQuery>,
) -> Json<Value> {
    let limit = query.limit.unwrap_or(10);

    let results = match retrieve_memories(state.store.as_ref(), &query.q, Some(limit), None).await {
        Ok(records) => records
            .iter()
            .map(|r| {
                json!({
                    "id": r.memory_id,
                    "content": r.content,
                    "summary": r.summary,
                    "kind": r.kind.to_string(),
                    "tier": r.tier.to_string(),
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
