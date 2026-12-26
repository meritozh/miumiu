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
    use crate::harness::ledger::{ArtifactRef, AttemptPhase, AttemptReport, AttemptScope};
    use crate::harness::RoutingDecision;
    use crate::runtime::conversation::{ConversationStatus, ConversationTurnRecord};
    use crate::runtime::run::{RunContext, RunEngine, RunKind};
    use miumiu_contracts::harness::ChildCall;
    use miumiu_contracts::memory::{MemoryClass, NewMemoryRequest};
    use miumiu_contracts::session::PurgeBlocker;
    use mmdb::context::{MemoryBody, MemoryInput, MemoryOrigin, SessionState, TurnState};
    use std::time::Duration;

    /// The child session of the call `key` made in `parent`'s turn, with
    /// the call's run begun and its turn left open, as a call in doubt
    /// leaves them.
    async fn child_call_left_open(runtime: &Runtime, parent: &RunContext, key: &str) -> (ChildCall, RunContext) {
        let child = runtime.store.child_session(&parent.session_id, &parent.run_id, key).unwrap();
        let run = parent.in_child_session(&child.session, &child.run, &Default::default());
        drop(RunEngine::new(runtime.store.clone()).begin_child(run.clone()).await.unwrap().expect("the child's run begins"));
        let opened = ConversationTurnRecord::new(&child.session, &child.run, RunKind::Subagent, "look it up");
        let task = vec![crate::llm::types::ChatContentPart::text("look it up")];
        runtime.context.begin_child_turn(run.clone(), task, opened, Vec::new()).await.unwrap();
        (child, run)
    }

    async fn close(runtime: &Runtime, run: &RunContext) {
        let failed = crate::runtime::context::turn_outcome(ConversationStatus::Failed, Some("nothing was written"), None, None).unwrap();
        runtime.context.close_turn(run, failed, None).await.unwrap();
    }

    /// The chat session `session` with one child call, each with a settled
    /// attempt (its result projected) whose answer is `said`: the answers'
    /// pins, the parent's first.
    async fn answered_alike(runtime: &Runtime, session: &str, said: &str) -> [ArtifactRef; 2] {
        let parent = RunContext::chat(session, runtime.feature_snapshot());
        let delegated = format!("delegated-{session}");
        runtime.context.append_once(&parent, delegated, mmdb::context::HistoryKind::Notice, json!({"said": "delegate it"})).await.unwrap();
        let (_, child_run) = child_call_left_open(runtime, &parent, "call-1").await;
        close(runtime, &child_run).await;
        let ledger = runtime.harness().ledger();
        let builtin = RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected: Some("builtin".into()),
            reason: "builtin_default".into(),
            candidates: vec![],
            workspace: None,
            profile_rev: None,
        };
        [&parent, &child_run].map(|run| {
            let attempt = ledger.dispatch(run, None, builtin.clone(), AttemptScope::default()).unwrap();
            ledger.accepted(&attempt.key, None).unwrap();
            let pin = ledger.artifact(&attempt.key, "answer", said).unwrap();
            ledger.finish(&attempt.key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
            ledger.ack_projection(&attempt.key).unwrap();
            pin
        })
    }

    /// Whether the text `pin` names is gone from the ledger.
    fn answer_gone(runtime: &Runtime, pin: &ArtifactRef) -> bool {
        match runtime.harness().ledger().read_artifact(pin) {
            Ok(_) => false,
            Err(error) if error.to_string().contains("artifact content unavailable") => true,
            Err(error) => panic!("{error:#}"),
        }
    }

    /// Purges `session` alone in mmdb, as a purge cut short after it leaves it.
    async fn purge_alone(runtime: &Runtime, session: &str) {
        let session = session.to_owned();
        runtime.context.call(runtime.context.access(None, mmdb::Actor::System), move |store| store.purge_session(&session)).await.unwrap();
    }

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
        let mine = if runtime.feature_snapshot().contains_feature_id(crate::features::KNOWLEDGE_MEMORY) {
            Some(client.add_memory(&NewMemoryRequest { class: MemoryClass::Personal, text: "I am vegetarian".into(), operation_id: None }).await.unwrap())
        } else {
            None
        };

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
        for gone in [client.session("purge-me").await.err(), client.purge_preview("purge-me").await.err()] {
            assert!(gone.expect("refused").to_string().contains("404"));
        }
        assert!(runtime.store.list_chat_sessions(100).await.unwrap().iter().all(|s| s.session_id != "purge-me"));
        if let Some(mine) = mine {
            assert!(client.memory(&distilled.record.id.to_string()).await.unwrap_err().to_string().contains("404"));
            assert_eq!(client.memory(&mine.id).await.unwrap().memory.text, "I am vegetarian");
        } else {
            assert!(runtime.context.memory_detail(&distilled.record.id.to_string()).await.is_err());
        }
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
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A session's child sessions (the agent calls made in its turns) end
    /// with it. A call's turn left open, as a call in doubt leaves it, keeps
    /// the session from being purged (and stops a purge past the guard
    /// before the session ends); once it is closed the purge ends the
    /// children first, then the session, and their copies here go too. A
    /// purge cut short after a child ended leaves the session as it was, so
    /// the same confirmation purges it and its other children.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_purge_waits_for_the_sessions_child_calls_and_ends_them_first() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        let parent = RunContext::chat("parent", runtime.feature_snapshot());
        runtime.context.append_once(&parent, "delegated".into(), mmdb::context::HistoryKind::Notice, json!({"said": "delegate it"})).await.unwrap();
        let (cut_short, cut_short_run) = child_call_left_open(&runtime, &parent, "call-1").await;
        let (left, left_run) = child_call_left_open(&runtime, &parent, "call-2").await;
        let active = |session: &str| {
            let (runtime, session) = (runtime.clone(), session.to_owned());
            async move { runtime.context.session_state(&session).await.unwrap() == SessionState::Active }
        };

        // mmdb ends no session with a turn open, and the children end
        // first: past the guard, the purge stops at a child and ends nothing.
        assert!(runtime.context.purge_session("parent").await.is_err());
        for session in ["parent", cut_short.session.as_str(), left.session.as_str()] {
            assert!(active(session).await, "{session} stays");
        }

        let open = client.purge_preview("parent").await.unwrap();
        let blockers = [PurgeBlocker::OpenTurn { run_id: cut_short.run.clone() }, PurgeBlocker::OpenTurn { run_id: left.run.clone() }];
        assert_eq!(open.blockers.len(), 2);
        assert!(blockers.iter().all(|blocker| open.blockers.contains(blocker)), "{:?}", open.blockers);
        let refused = client.purge_session("parent", &open.digest).await.unwrap_err().to_string();
        assert!(refused.contains("409") && refused.contains("cannot be purged"), "{refused}");
        for session in ["parent", cut_short.session.as_str(), left.session.as_str()] {
            assert!(active(session).await, "{session} stays");
        }

        close(&runtime, &cut_short_run).await;
        close(&runtime, &left_run).await;
        let preview = client.purge_preview("parent").await.unwrap();
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        purge_alone(&runtime, &cut_short.session).await;
        let again = client.purge_preview("parent").await.unwrap();
        assert_eq!((again.digest.as_str(), again.blockers.len()), (preview.digest.as_str(), 0), "the session is as it was");

        let runs = RunEngine::new(runtime.store.clone());
        assert!(runs.get_run(&left.run).unwrap().is_some());
        client.purge_session("parent", &preview.digest).await.unwrap();
        for session in ["parent", cut_short.session.as_str(), left.session.as_str()] {
            assert!(runtime.context.is_purged(session).await.unwrap(), "{session} is purged");
        }
        for run in [&cut_short.run, &left.run] {
            assert!(runs.get_run(run).unwrap().is_none(), "the child's run record goes with it");
        }
        until_swept(&runtime).await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// The ledger keeps an answer once, by its text, so a session and its
    /// child call that answered alike share it. Their purge deletes it, also
    /// when the purge is cut short after mmdb and the sweeper forgets their
    /// copies one session after the other; settled attempts keep no session
    /// from being purged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_purge_deletes_an_answer_the_session_and_its_child_call_share() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let purged = answered_alike(&runtime, "parent", "No matches found.").await;
        let swept = answered_alike(&runtime, "other", "Nothing to report.").await;

        let preview = server.client.purge_preview("parent").await.unwrap();
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        server.client.purge_session("parent", &preview.digest).await.unwrap();
        assert!(purged.iter().all(|pin| answer_gone(&runtime, pin)), "the purge deletes the answer they shared");
        assert!(!swept.iter().any(|pin| answer_gone(&runtime, pin)), "another session's answer stays");

        // Cut short after mmdb: the sweeper forgets the copies.
        runtime.context.purge_session("other").await.unwrap();
        runtime.session_sweeper.wake();
        until_swept(&runtime).await;
        assert!(swept.iter().all(|pin| answer_gone(&runtime, pin)), "the sweeper deletes the answer they shared");
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A session's child sessions keep it from expiring while a call's turn
    /// is open, and expire with it, first (an open child turn stops the
    /// expiry before the session ends): not while the session has moved
    /// since it was distilled, and a child a purge cut short ended stays
    /// purged. Purged later, the expired session takes its children along.
    #[cfg(feature = "feature-memory")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expiry_waits_for_the_sessions_child_calls_and_ends_them_first() {
        use crate::runtime::session_purge::Expiry;
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let parent = RunContext::chat("parent", runtime.feature_snapshot());
        runtime.context.append_once(&parent, "delegated".into(), mmdb::context::HistoryKind::Notice, json!({"said": "delegate it"})).await.unwrap();
        let (child, child_run) = child_call_left_open(&runtime, &parent, "call-1").await;
        let (purged, purged_run) = child_call_left_open(&runtime, &parent, "call-2").await;
        let state = |session: &str| {
            let (runtime, session) = (runtime.clone(), session.to_owned());
            async move { runtime.context.session_state(&session).await.unwrap() }
        };
        let expirer = runtime.session_expirer();
        // The children end first: past the guard, the expiry stops at a
        // child whose turn is open and ends nothing.
        assert!(runtime.context.expire_session("parent", None).await.is_err());
        for session in ["parent", child.session.as_str(), purged.session.as_str()] {
            assert_eq!(state(session).await, SessionState::Active, "{session} stays");
        }
        close(&runtime, &purged_run).await;

        let blocked = expirer.expire("parent", None).await.unwrap();
        assert_eq!(blocked, Expiry::Blocked(vec![PurgeBlocker::OpenTurn { run_id: child.run.clone() }]));
        assert_eq!((state("parent").await, state(&child.session).await), (SessionState::Active, SessionState::Active));

        close(&runtime, &child_run).await;
        assert_eq!(expirer.expire("parent", Some(0)).await.unwrap(), Expiry::Moved);
        assert_eq!(state(&child.session).await, SessionState::Active, "a child of a session that moved stays");

        purge_alone(&runtime, &purged.session).await;
        assert_eq!(expirer.expire("parent", None).await.unwrap(), Expiry::Expired);
        assert!(matches!(state("parent").await, SessionState::Expired { .. }));
        assert!(matches!(state(&child.session).await, SessionState::Expired { .. }));
        assert!(matches!(state(&purged.session).await, SessionState::Purged { .. }));

        let preview = server.client.purge_preview("parent").await.unwrap();
        server.client.purge_session("parent", &preview.digest).await.unwrap();
        assert!(matches!(state(&child.session).await, SessionState::Purged { .. }));
        until_swept(&runtime).await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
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
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }
}
