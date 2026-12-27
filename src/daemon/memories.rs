//! Authenticated HTTP adapter for the owner's memory controls; the context
//! coordinator owns what they mean.
use super::server::ApiError;
use crate::runtime::chat_runtime::Runtime;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use miumiu_contracts::memory::{
    ClearMemoriesResponse, EditMemoryRequest, ForgetMemoryQuery, MemoryDetail, MemoryListQuery,
    MemoryPage, MemoryView, NewMemoryRequest,
};
use std::sync::Arc;

const DEFAULT_PAGE: usize = 50;

pub(super) fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/v1/memories", get(list).post(add))
        .route("/v1/memories/clear", post(clear))
        .route("/v1/memories/{id}", get(show).patch(edit).delete(forget))
}

/// Memories are part of `knowledge/memory`; without it there is nothing to control.
fn require_memory(runtime: &Runtime) -> Result<(), ApiError> {
    if runtime
        .feature_snapshot()
        .contains_feature_id(crate::features::KNOWLEDGE_MEMORY)
    {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "ok": false, "code": "feature_unavailable", "error": "knowledge/memory is not enabled" }),
        ))
    }
}

async fn list(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<MemoryListQuery>,
) -> Result<Json<MemoryPage>, ApiError> {
    require_memory(&runtime)?;
    let mut page = runtime
        .context
        .memories(query.class, query.cursor, query.limit.unwrap_or(DEFAULT_PAGE))
        .await
        .map_err(|e| ApiError::context("listMemories", &e))?;
    page.distillation = Some(runtime.distillation_state());
    Ok(Json(page))
}

async fn show(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
) -> Result<Json<MemoryDetail>, ApiError> {
    require_memory(&runtime)?;
    runtime
        .context
        .memory_detail(&id)
        .await
        .map(Json)
        .map_err(|e| ApiError::context("showMemory", &e))
}

async fn add(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<NewMemoryRequest>,
) -> Result<impl IntoResponse, ApiError> {
    require_memory(&runtime)?;
    let operation = request.operation_id.unwrap_or_default();
    let memory = runtime
        .context
        .add_memory(operation, request.class, request.text)
        .await
        .map_err(|e| ApiError::context("addMemory", &e))?;
    Ok((StatusCode::CREATED, Json(memory)))
}

async fn edit(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
    Json(request): Json<EditMemoryRequest>,
) -> Result<Json<MemoryView>, ApiError> {
    require_memory(&runtime)?;
    let operation = request.operation_id.unwrap_or_default();
    runtime
        .context
        .edit_memory(operation, &id, request.text, request.expected_revision)
        .await
        .map(Json)
        .map_err(|e| ApiError::context("editMemory", &e))
}

async fn forget(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
    Query(query): Query<ForgetMemoryQuery>,
) -> Result<Json<MemoryView>, ApiError> {
    require_memory(&runtime)?;
    let operation = query.operation_id.unwrap_or_default();
    runtime
        .context
        .forget_memory(operation, &id, query.expected_revision)
        .await
        .map(Json)
        .map_err(|e| ApiError::context("forgetMemory", &e))
}

async fn clear(State(runtime): State<Arc<Runtime>>) -> Result<Json<ClearMemoriesResponse>, ApiError> {
    require_memory(&runtime)?;
    let forgotten = runtime
        .context
        .clear_distilled_memories()
        .await
        .map_err(|e| ApiError::context("clearMemories", &e))?;
    Ok(Json(ClearMemoriesResponse { forgotten }))
}

#[cfg(all(test, feature = "feature-memory"))]
mod tests {
    use super::*;
    use crate::daemon::testing::standard_runtime as runtime;
    use crate::runtime::run::{RunContext, RunKind};
    use miumiu_contracts::memory::{MemoryClass, MemoryOrigin, MemorySourceState, MemoryState};
    use mmdb::context::{MemoryBody, MemoryInput};
    use mmdb::OperationId;

    fn distilled(runtime: &Runtime, class: mmdb::context::MemoryClass, text: &str, sources: Vec<mmdb::context::RecordPin>) -> String {
        let harness = runtime.context.database.context(runtime.context.access(None, mmdb::Actor::System)).unwrap();
        let body = MemoryBody { class, text: text.into(), origin: mmdb::context::MemoryOrigin::Distilled };
        harness.save_memory(OperationId::new(), MemoryInput { body, sources }).unwrap().pin.record.id.to_string()
    }

    /// A runtime whose config.json is the test default with `edit` applied.
    async fn runtime_with(dir: &tempfile::TempDir, edit: impl FnOnce(&mut serde_json::Value)) -> Arc<Runtime> {
        use serde_json::json;
        let paths = crate::memory::paths::RuntimePaths::resolve(dir.path().join("data").to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let route = json!({"provider":"openai","model":"gpt-4o"});
        let agents = crate::runtime::config::AgentProfilesConfig::from_profile(plugin_config::compiled_default_profile());
        let mut config = json!({"workspaceRoot":dir.path(),"agents":agents,
            "llm":{"providers":{"openai":{"apiKey":"test-only","baseUrl":"http://127.0.0.1:1"}},"routing":{"chat":route,"general":route}}});
        edit(&mut config);
        std::fs::write(&paths.config, config.to_string()).unwrap();
        Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap())
    }

    #[tokio::test]
    async fn runtime_profile_without_memory_denies_memory_controls() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(&dir, |config| {
            config["agents"] = serde_json::json!({ "defaultProfile": "reader", "profiles": {
                "reader": { "id": "reader", "revision": 1, "features": [{ "feature": crate::features::WORKSPACE_READ }] }
            } });
        }).await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let error = server.client.memories(&MemoryListQuery::default()).await.unwrap_err();
        assert!(error.to_string().contains("503"), "{error}");
        drop(server);
        runtime.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_memory_list_says_whether_distillation_runs() {
        use miumiu_contracts::memory::DistillationState;
        let cases: [(fn(&mut serde_json::Value), DistillationState); 3] = [
            (|_| {}, DistillationState::Active),
            (|c| c["memory"] = serde_json::json!({"distill": {"enabled": false}}), DistillationState::Disabled),
            // Conversation content may go only to the chat provider or a trusted one.
            (|c| {
                c["llm"]["providers"]["anthropic"] = serde_json::json!({"apiKey": "test-only", "baseUrl": "http://127.0.0.1:1"});
                c["llm"]["routing"]["general"] = serde_json::json!({"provider": "anthropic", "model": "claude-sonnet-4-5"});
            }, DistillationState::Unrouted),
        ];
        for (edit, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let runtime = runtime_with(&dir, edit).await;
            let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
            let page = server.client.memories(&MemoryListQuery::default()).await.unwrap();
            assert_eq!(page.distillation, Some(expected));
            drop(server);
            runtime.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_controls_list_show_edit_forget_and_clear_keeps_the_owners_own() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(&dir).await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let client = &server.client;

        let mine = client
            .add_memory(&NewMemoryRequest { class: MemoryClass::Personal, text: "I am vegetarian".into(), operation_id: None })
            .await
            .unwrap();
        assert_eq!((mine.origin, mine.state, mine.source_count), (MemoryOrigin::Owner, MemoryState::Active, 0));

        // A distilled personal memory from a user message, and a distilled knowledge memory.
        let run = RunContext::chat("tea-chat", runtime.feature_snapshot());
        let record = crate::runtime::conversation::ConversationTurnRecord::new("tea-chat", &run.run_id, RunKind::Chat, "I drink oolong every morning");
        let parts = vec![crate::llm::types::ChatContentPart::text("I drink oolong every morning")];
        let turn = runtime.context.begin_turn(run.clone(), parts, record, None).await.unwrap();
        let tea = distilled(&runtime, mmdb::context::MemoryClass::Personal, "drinks oolong every morning", vec![turn.user.pin.clone()]);
        let fact = distilled(&runtime, mmdb::context::MemoryClass::Knowledge, "zircon deploys on Tuesdays", Vec::new());

        let all = client.memories(&MemoryListQuery::default()).await.unwrap();
        let ids: Vec<_> = all.memories.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[2], fact, "personal memories come first");
        let knowledge = client.memories(&MemoryListQuery { class: Some(MemoryClass::Knowledge), ..Default::default() }).await.unwrap();
        assert_eq!(knowledge.memories.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), [fact.as_str()]);
        // One at a time across both classes.
        let mut query = MemoryListQuery { limit: Some(1), ..Default::default() };
        let mut paged = Vec::new();
        loop {
            let page = client.memories(&query).await.unwrap();
            paged.extend(page.memories.into_iter().map(|m| m.id));
            match page.next {
                Some(next) => query.cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(paged, ids);

        let shown = client.memory(&tea).await.unwrap();
        assert_eq!(shown.sources.len(), 1);
        let source = &shown.sources[0];
        assert_eq!((source.session_id.as_str(), source.state), ("tea-chat", MemorySourceState::Available));
        assert_eq!(source.excerpt.as_deref(), Some("I drink oolong every morning"));

        // Rewriting a distilled memory makes it the owner's; a stale rewrite is refused.
        let edited = client
            .edit_memory(&fact, &EditMemoryRequest { text: "zircon deploys on Wednesdays".into(), expected_revision: Some(1), operation_id: None })
            .await
            .unwrap();
        assert_eq!((edited.revision, edited.origin, edited.source_count), (2, MemoryOrigin::Owner, 0));
        let stale = client
            .edit_memory(&fact, &EditMemoryRequest { text: "again".into(), expected_revision: Some(1), operation_id: None })
            .await
            .unwrap_err()
            .to_string();
        assert!(stale.contains("409"), "{stale}");

        // The source session expires: the memory stays, its source reads as gone.
        let outcome = crate::runtime::context::turn_outcome(crate::runtime::conversation::ConversationStatus::Completed, None, None, None).unwrap();
        runtime.context.close_turn(&run, outcome, None).await.unwrap();
        runtime.context.call(runtime.context.access(None, mmdb::Actor::System), |store| store.expire_session("tea-chat")).await.unwrap();
        let expired = client.memory(&tea).await.unwrap().sources.remove(0);
        assert_eq!((expired.state, expired.state.note(), expired.excerpt), (MemorySourceState::Expired, Some("原文已过期"), None));

        assert_eq!(client.clear_memories().await.unwrap().forgotten, 1);
        let left: Vec<_> = client.memories(&MemoryListQuery::default()).await.unwrap().memories.into_iter().map(|m| m.id).collect();
        assert_eq!(left, [mine.id.clone(), fact.clone()], "only the distilled memory is forgotten");
        assert_eq!(client.memory(&tea).await.unwrap().memory.state, MemoryState::Forgotten);

        let forgotten = client.forget_memory(&mine.id, &ForgetMemoryQuery::default()).await.unwrap();
        assert_eq!(forgotten.state, MemoryState::Forgotten);
        assert_eq!(client.memories(&MemoryListQuery::default()).await.unwrap().memories.len(), 1);

        let missing = client.memory(&ulid::Ulid::generate().to_string()).await.unwrap_err().to_string();
        assert!(missing.contains("404"), "{missing}");
        let invalid = client.memory("not-a-memory").await.unwrap_err().to_string();
        assert!(invalid.contains("400"), "{invalid}");
        let blank = client
            .add_memory(&NewMemoryRequest { class: MemoryClass::Knowledge, text: "  ".into(), operation_id: None })
            .await
            .unwrap_err()
            .to_string();
        assert!(blank.contains("400"), "{blank}");
        runtime.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
    }
}
