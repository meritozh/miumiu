use crate::memory::store::MemoryStore;
use crate::transport::session::SessionManager;
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct HttpTransport {
    port: u16,
    sessions: Arc<RwLock<SessionManager>>,
    store: Arc<MemoryStore>,
}

impl HttpTransport {
    pub fn new(sessions: SessionManager, store: Arc<MemoryStore>, port: u16) -> Self {
        Self {
            port,
            sessions: Arc::new(RwLock::new(sessions)),
            store,
        }
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        let sessions = self.sessions.clone();
        let store = self.store.clone();
        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/chat", post(chat_handler))
            .route("/memory/search", get(memory_search_handler))
            .with_state((sessions, store));

        let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{}", self.port)).await?;
        tracing::info!("HTTP transport listening on 127.0.0.1:{}", self.port);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap_or_default();
        });
        Ok(())
    }

    pub async fn stop(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn health_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn chat_handler(
    State((sessions, _store)): State<(
        Arc<RwLock<SessionManager>>,
        Arc<MemoryStore>,
    )>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let message = body["message"].as_str().unwrap_or("");
    let session_id = body["sessionId"]
        .as_str()
        .map(|s| s.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut sessions = sessions.write().await;
    if message.is_empty() {
        return Json(serde_json::json!({
            "sessionId": session_id,
            "messages": [],
        }));
    }
    sessions.append_message(&session_id, "user", message);
    let history = sessions.get_history(&session_id);
    Json(serde_json::json!({
        "sessionId": session_id,
        "messages": history,
    }))
}

async fn memory_search_handler(
    State((_sessions, store)): State<(
        Arc<RwLock<SessionManager>>,
        Arc<MemoryStore>,
    )>,
    query: axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let q = query.get("q").cloned().unwrap_or_default();
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);

    let results = match crate::memory::retriever::retrieve_memories(
        &*store, &q, Some(limit), None,
    )
    .await
    {
        Ok(records) => records
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.memory_id,
                    "content": r.content,
                    "summary": r.summary,
                    "kind": r.kind.to_string(),
                    "tier": r.tier.to_string(),
                })
            })
            .collect::<Vec<_>>(),
        Err(e) => {
            return Json(serde_json::json!({
                "query": q,
                "results": [],
                "error": e.to_string(),
            }));
        }
    };

    Json(serde_json::json!({
        "query": q,
        "results": results,
    }))
}
