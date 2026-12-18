//! Authenticated HTTP adapter for purging a chat session: a preview, then a
//! confirmation with its digest. The runtime owns what a purge does.
use super::server::ApiError;
use crate::runtime::chat_runtime::Runtime;
use crate::runtime::session_purge::PurgeRefusal;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use miumiu_contracts::session::{SessionPurgePreview, SessionPurgeReceipt, SessionPurgeRequest};
use serde_json::json;
use std::sync::Arc;

pub(super) fn routes() -> Router<Arc<Runtime>> {
    Router::new().route("/v1/sessions/{session_id}/purge", get(preview).post(purge))
}

fn purge_error(operation: &str, error: &anyhow::Error) -> ApiError {
    let Some(refusal) = error.downcast_ref::<PurgeRefusal>() else {
        return ApiError::context(operation, error);
    };
    let (status, code) = match refusal {
        PurgeRefusal::Unknown => (StatusCode::NOT_FOUND, "not_found"),
        PurgeRefusal::Busy => (StatusCode::CONFLICT, "busy"),
        PurgeRefusal::PreviewChanged => (StatusCode::CONFLICT, "preview_changed"),
        PurgeRefusal::Blocked(_) => (StatusCode::CONFLICT, "blocked"),
    };
    let mut body = json!({ "ok": false, "code": code, "error": refusal.to_string() });
    if let PurgeRefusal::Blocked(blockers) = refusal {
        body["blockers"] = json!(blockers);
    }
    ApiError(status, body)
}

async fn preview(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
) -> Result<Json<SessionPurgePreview>, ApiError> {
    runtime
        .purge_preview(&session_id)
        .await
        .map(Json)
        .map_err(|e| purge_error("previewPurge", &e))
}

async fn purge(
    State(runtime): State<Arc<Runtime>>,
    Path(session_id): Path<String>,
    Json(request): Json<SessionPurgeRequest>,
) -> Result<Json<SessionPurgeReceipt>, ApiError> {
    let receipt = runtime
        .purge_session(&session_id, &request.digest)
        .await
        .map_err(|e| purge_error("purgeSession", &e))?;
    runtime.control_events().sessions_changed().await;
    Ok(Json(receipt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::testing::{standard_runtime, TestServer};
    use crate::runtime::conversation::{ConversationStatus, ConversationTurnRecord};
    use crate::runtime::run::{RunContext, RunKind};
    use miumiu_contracts::memory::{MemoryClass, NewMemoryRequest};
    use miumiu_contracts::session::PurgeBlocker;
    use mmdb::context::{MemoryBody, MemoryInput, MemoryOrigin, TurnState};
    use std::time::Duration;

    async fn until_swept(runtime: &Runtime) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !runtime.context.pending_sweeps().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the sweep finishes");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_purge_is_previewed_confirmed_by_digest_and_erases_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        const SAID: &str = "my bank is in Lyon";

        let run = RunContext::chat("purge-me", runtime.feature_snapshot());
        let record = ConversationTurnRecord::new("purge-me", &run.run_id, RunKind::Chat, SAID);
        let parts = vec![crate::llm::types::ChatContentPart::text(SAID)];
        let turn = runtime.context.begin_turn(run.clone(), parts, record, None).await.unwrap();
        let harness = runtime.context.database.context(runtime.context.access(None, mmdb::Actor::System)).unwrap();
        let body = MemoryBody { class: mmdb::context::MemoryClass::Personal, text: "banks in Lyon".into(), origin: MemoryOrigin::Distilled };
        let distilled = harness.save_memory(mmdb::OperationId::new(), MemoryInput { body, sources: vec![turn.user.pin.clone()] }).unwrap().pin;
        let mine = client.add_memory(&NewMemoryRequest { class: MemoryClass::Personal, text: "I am vegetarian".into(), operation_id: None }).await.unwrap();

        // A running turn blocks the purge.
        let open = client.purge_preview("purge-me").await.unwrap();
        assert_eq!(open.blockers, [PurgeBlocker::OpenTurn { run_id: run.run_id.clone() }]);
        let refused = client.purge_session("purge-me", &open.digest).await.unwrap_err().to_string();
        assert!(refused.contains("409") && refused.contains("cannot be purged"), "{refused}");
        let failed = crate::runtime::context::turn_outcome(ConversationStatus::Failed, Some(&format!("provider echoed: {SAID}")), None, None).unwrap();
        runtime.context.close_turn(&run, failed, None).await.unwrap();

        let preview = client.purge_preview("purge-me").await.unwrap();
        assert!(preview.blockers.is_empty() && preview.forks.is_empty());
        assert_eq!(preview.memories.iter().map(|m| m.id.clone()).collect::<Vec<_>>(), [distilled.record.id.to_string()]);
        // A record written after the preview moves the session: its digest no longer confirms.
        let later = RunContext::chat("purge-me", runtime.feature_snapshot());
        runtime.context.append_once(&later, "later".into(), mmdb::context::HistoryKind::Notice, serde_json::json!({"note": "later"})).await.unwrap();
        let stale = client.purge_session("purge-me", &preview.digest).await.unwrap_err().to_string();
        assert!(stale.contains("409") && stale.contains("preview it again"), "{stale}");

        // An unknown session is not found.
        assert!(client.purge_preview("never-was").await.unwrap_err().to_string().contains("404"));

        // The distiller's rows of the session go with it; another session's stay.
        let state = runtime.store.state();
        for key in ["plan/purge-me", "watermark/purge-me", "watermark/other"] {
            state.put("memory.distill_v1", key, serde_json::json!({"through": 1})).unwrap();
        }

        let preview = client.purge_preview("purge-me").await.unwrap();
        let receipt = client.purge_session("purge-me", &preview.digest).await.unwrap();
        assert_eq!(receipt.memories_erased, 1);
        let rows: Vec<_> = state.scan_prefix("memory.distill_v1", b"", 10).unwrap().into_iter().map(|e| String::from_utf8(e.key).unwrap()).collect();
        assert_eq!(rows, ["watermark/other"]);
        for gone in [client.session("purge-me").await.err(), client.purge_preview("purge-me").await.err(), client.memory(&distilled.record.id.to_string()).await.err()] {
            assert!(gone.expect("refused").to_string().contains("404"));
        }
        assert!(runtime.store.list_chat_sessions(100).await.unwrap().iter().all(|s| s.session_id != "purge-me"));
        assert_eq!(client.memory(&mine.id).await.unwrap().memory.text, "I am vegetarian");
        assert!(runtime.store.state().get("runtime.chat_sessions", "purge-me").unwrap().is_none());
        let listing = crate::runtime::context::ContextReadRequest::History { session: "purge-me".into(), after: 0, limit: 10 };
        let refused = client.post_json::<serde_json::Value, _>("/context/read", &listing).await.unwrap_err().to_string();
        assert!(refused.contains("404"), "{refused}");

        // Nothing writes into it any more, and nothing recreates its record.
        let message = crate::daemon::client::ChatSubmission::new("still there?".into(), "still there?".into());
        let refused = client.submit_chat("purge-me", &message).await.err().expect("refused").to_string();
        assert!(refused.contains("404"), "{refused}");
        let tool = serde_json::json!({"operationId": "after-purge", "sessionId": "purge-me", "tool": "read", "input": {"path": "notes.txt"}});
        let refused = client.post_json::<serde_json::Value, _>("/v1/tools/execute", &tool).await.unwrap_err().to_string();
        assert!(refused.contains("404"), "{refused}");
        assert!(runtime.store.state().get("runtime.chat_sessions", "purge-me").unwrap().is_none());

        // The sweep deletes its payloads and the error text its headers kept.
        until_swept(&runtime).await;
        let (session, chat_run) = ("purge-me".to_owned(), run.run_id.clone());
        let state = runtime.context.call(runtime.context.access(None, mmdb::Actor::System), move |store| store.turn(&session, &chat_run)).await.unwrap();
        assert!(matches!(state, Some(TurnState::Closed(summary)) if summary.outcome.error.is_none()));
        runtime.shutdown(Duration::from_millis(100)).await.unwrap();
    }

    /// The default session ends like any other. The next request for it gets
    /// a fresh one, and an ended one is never handed out again, also after a
    /// restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_default_session_is_replaced_once_purged_or_expired() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        let first = client.bootstrap().await.unwrap().default_session_id;
        assert!(first.starts_with("chat-"));
        let run = RunContext::chat(&first, runtime.feature_snapshot());
        runtime.context.append_once(&run, "said".into(), mmdb::context::HistoryKind::Notice, json!({"said": "hi"})).await.unwrap();

        // Purged: it is gone, and a fresh session takes its place.
        let preview = client.purge_preview(&first).await.unwrap();
        assert!(preview.blockers.is_empty());
        client.purge_session(&first, &preview.digest).await.unwrap();
        let boot = client.bootstrap().await.unwrap();
        let second = boot.default_session_id;
        assert!(second != first && second.starts_with("chat-"));
        assert!(boot.sessions.iter().any(|s| s.session_id == second));
        assert!(boot.sessions.iter().all(|s| s.session_id != first));
        assert!(client.session(&first).await.unwrap_err().to_string().contains("404"));

        // Expired: it takes no message, and a fresh session takes its place.
        let expiring = second.clone();
        runtime.context.call(runtime.context.access(None, mmdb::Actor::System), move |store| store.expire_session(&expiring)).await.unwrap();
        let third = client.bootstrap().await.unwrap().default_session_id;
        assert!(third != second && third != first);
        let message = crate::daemon::client::ChatSubmission::new("hello?".into(), "hello?".into());
        let refused = client.submit_chat(&second, &message).await.err().expect("refused").to_string();
        assert!(refused.contains("409"), "{refused}");

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&runtime) > 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the server lets go of the runtime");
        drop(runtime);

        // After a restart the default is still the third; neither ended one comes back.
        let runtime = standard_runtime(&dir).await;
        let boot = crate::daemon::server::build_bootstrap(&runtime).await.unwrap();
        assert_eq!(boot.default_session_id, third);
        assert!(boot.sessions.iter().all(|s| s.session_id != first));
        assert!(boot.sessions.iter().any(|s| s.session_id == second && s.expired_at_ts.is_some()));
        assert!(runtime.store.state().get("runtime.chat_sessions", &first).unwrap().is_none());
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// An expired session takes no message (409) and can still be purged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expired_session_takes_no_message_and_can_still_be_purged() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        runtime.store.record_chat_activity("expired").await.unwrap();
        let run = RunContext::chat("expired", runtime.feature_snapshot());
        runtime.context.append_once(&run, "expired-said".into(), mmdb::context::HistoryKind::Notice, serde_json::json!({"said": "expired"})).await.unwrap();
        runtime.context.call(runtime.context.access(None, mmdb::Actor::System), |store| store.expire_session("expired")).await.unwrap();

        let message = crate::daemon::client::ChatSubmission::new("hello?".into(), "hello?".into());
        let refused = client.submit_chat("expired", &message).await.err().expect("refused").to_string();
        assert!(refused.contains("409") && refused.contains("expired"), "{refused}");
        let preview = client.purge_preview("expired").await.unwrap();
        let mut events = runtime.control_events().subscribe();
        client.purge_session("expired", &preview.digest).await.unwrap();
        assert!(runtime.context.is_purged("expired").await.unwrap());
        assert!(client.session("expired").await.unwrap_err().to_string().contains("404"));
        // Clients are told: the session list they get no longer has it.
        match events.try_recv() {
            Ok(crate::daemon::protocol::DaemonEventPayload::SessionsChanged(sessions)) => {
                assert!(sessions.iter().all(|s| s.session_id != "expired"));
            }
            other => panic!("a purge pushes the session list, got {other:?}"),
        }
        runtime.shutdown(Duration::from_millis(100)).await.unwrap();
    }
}
