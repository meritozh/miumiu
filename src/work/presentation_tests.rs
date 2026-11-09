use super::integration_tests::{create_request, features, runtime};
use super::*;
use crate::work::{
    context::{SaveContent, WorkContext},
    ContentKind,
};

#[tokio::test]
async fn cold_context_recovery_preserves_internal_content_and_ordinary_chat() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let receipt = runtime.create(features(), create_request(&f)).unwrap();
    let content = WorkContext::new(f.engine.clone());
    let record = content
        .save(SaveContent {
            identity: "cold-recovery-note".into(),
            work_id: Some(receipt.work_id),
            binding: None,
            run_id: None,
            kind: ContentKind::Note,
            body: "internal work material survives restart".into(),
            sources: vec![f.view(receipt.work_id).spec.definition.goal.clone()],
        })
        .unwrap();
    f.runtime
        .ensure_chat_session("ordinary", "chat")
        .await
        .unwrap();
    let before = f.view(receipt.work_id);
    let intake = f
        .runtime
        .internal_session(crate::runtime::store::InternalSessionPurpose::WorkIntake)
        .unwrap();
    let material = f
        .runtime
        .internal_session(crate::runtime::store::InternalSessionPurpose::WorkContent {
            work_id: receipt.work_id,
        })
        .unwrap();
    drop(content);
    drop(runtime);
    let f = f.reopen();
    let context =
        crate::runtime::context::ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    context.recover_interrupted().await.unwrap();
    context.recover_interrupted().await.unwrap();
    assert_eq!(f.view(receipt.work_id), before);
    assert!(f.runtime.claim_chat_session(&intake).is_err());
    assert!(f.runtime.claim_chat_session(&material).is_err());
    let sessions = f.runtime.list_chat_sessions(100).await.unwrap();
    assert!(sessions.iter().any(|s| s.session_id == "ordinary"));
    assert!(!sessions
        .iter()
        .any(|s| s.session_id == intake || s.session_id == material));
    assert!(f
        .db
        .context(f.engine.access.clone())
        .unwrap()
        .inspect_header(&record.pin)
        .is_ok());
}

#[tokio::test]
async fn internal_history_is_claimed_before_writes_and_legacy_backfill_preserves_real_chat() {
    let f = Fixture::new();
    f.runtime
        .ensure_chat_session("work-intake", "chat")
        .await
        .unwrap();
    let content = WorkContext::new(f.engine.clone());
    let record = content
        .save(SaveContent {
            identity: "internal-purpose".into(),
            work_id: None,
            binding: None,
            run_id: None,
            kind: ContentKind::Input,
            body: "work creation original".into(),
            sources: vec![],
        })
        .unwrap();
    let header = f
        .engine
        .context
        .context(f.engine.access.clone())
        .unwrap()
        .inspect_header(&record.pin)
        .unwrap();
    let internal = header.history.unwrap().session;
    assert_ne!(internal, "work-intake");
    assert!(f.runtime.claim_chat_session(&internal).is_err());
    assert!(f.runtime.clear_conversation_turns(&internal).await.is_err());
    assert!(f.runtime.claim_chat_session("work-intake").is_ok());
    let original = f.user("human input");
    f.runtime.claim_chat_session("front").unwrap();
    content.adopt_input(&original.source).unwrap();
    // An old database has never written the purpose rows; a deleted row has
    // a tombstone revision and is not a valid legacy fixture.
    let legacy = std::sync::Arc::new(
        crate::runtime::store::RuntimeStore::open(f.dir.path().join("legacy")).unwrap(),
    );
    for namespace in ["runtime.work_content_v1", "runtime.work_sessions"] {
        let rows = f
            .runtime
            .shared_state()
            .scan_prefix(namespace, "", 10000)
            .unwrap();
        let writes = rows
            .into_iter()
            .filter(|row| {
                if namespace == "runtime.work_sessions" {
                    row.value.is_null()
                } else {
                    row.key.starts_with(b"receipt/") || row.key.starts_with(b"pin/")
                }
            })
            .map(|row| mmdb::StateMutation::Put {
                key: row.key,
                value: row.value,
                expected_revision: Some(0),
            })
            .collect();
        legacy.shared_state().apply(namespace, writes).unwrap();
    }
    WorkContext::prepare_session_ownership(&legacy, &f.db, "local-user").unwrap();
    {
        let context =
            crate::runtime::context::ContextCoordinator::new(f.db.clone(), legacy.clone()).unwrap();
        context.recover_interrupted().await.unwrap();
    }
    assert!(legacy.claim_chat_session(&internal).is_err());
    assert!(legacy.claim_chat_session("front").is_ok());
    let sessions = f.runtime.list_chat_sessions(100).await.unwrap();
    assert!(sessions.iter().any(|s| s.session_id == "work-intake"));
    assert!(!sessions.iter().any(|s| s.session_id == internal));
    let stable = f
        .runtime
        .internal_session(crate::runtime::store::InternalSessionPurpose::WorkIntake)
        .unwrap();
    assert_eq!(stable, internal);
    drop(content);
    let f = f.reopen();
    assert_eq!(
        f.runtime
            .internal_session(crate::runtime::store::InternalSessionPurpose::WorkIntake)
            .unwrap(),
        stable
    );
    assert!(f.runtime.claim_chat_session(&stable).is_err());
}

#[test]
fn bounded_details_preserve_exact_utf8_sources_and_read_operations_do_not_advance_work() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let mut request = create_request(&f);
    request.spec.goal = "中文🦀".repeat(1000);
    let receipt = runtime.create(features(), request.clone()).unwrap();
    let detail = runtime.detail(receipt.work_id, &features()).unwrap();
    assert_eq!(detail.view.revision, receipt.revision);
    assert!(detail.goal.text.len() <= 4096);
    assert!(request.spec.goal.starts_with(&detail.goal.text));
    assert_eq!(detail.goal.next_offset, Some(detail.goal.text.len() as u64));
    let metadata = runtime
        .content_record(receipt.work_id, &detail.goal.pin)
        .unwrap();
    let page = runtime
        .read(receipt.work_id, &detail.goal.pin, 0, 64 * 1024)
        .unwrap();
    let raw = serde_json::to_vec(&serde_json::json!({"text": request.spec.goal})).unwrap();
    assert_eq!(page.bytes, raw);
    assert_eq!(metadata.bytes, raw.len());
    let text = runtime
        .read_text(receipt.work_id, &detail.goal.pin, 0, 64 * 1024)
        .unwrap();
    assert_eq!(String::from_utf8(text.bytes).unwrap(), request.spec.goal);
    // JSON-looking human input remains verbatim rather than being unwrapped.
    let human = f.user(r#"{"text":"literal JSON input"}"#);
    let content = WorkContext::new(f.engine.clone());
    content.adopt_input(&human.source).unwrap();
    content.associate(receipt.work_id, &human.source).unwrap();
    assert_eq!(
        runtime
            .read_text(receipt.work_id, &human.source, 0, 1024)
            .unwrap()
            .bytes,
        br#"{"text":"literal JSON input"}"#
    );
    let before = f.view(receipt.work_id);
    let notifications = runtime.notifications(true, None, 50).unwrap();
    assert!(notifications.goals[&receipt.work_id].len() <= 512);
    runtime
        .read_notifications(crate::work::ReadNotifications::Through {
            high_water: notifications.high_water,
        })
        .unwrap();
    assert!(
        matches!(runtime.operation_status(request.operation_id).unwrap(), crate::work::WorkOperationStatus::Accepted { receipt: found } if found == receipt)
    );
    let unknown = runtime.operation_status(OperationId::new()).unwrap();
    assert!(matches!(unknown, crate::work::WorkOperationStatus::Unknown));
    assert_eq!(f.view(receipt.work_id), before);
    assert_eq!(runtime.sync().unwrap().change_cursor, receipt.change_cursor);
}

#[tokio::test]
async fn execution_inspection_is_work_bound_and_paginates_steps_without_starting_runs() {
    use crate::runtime::run::{RunEngine, RunPhase};
    let f = Fixture::new();
    let runtime = runtime(&f);
    let work = runtime
        .create(features(), create_request(&f))
        .unwrap()
        .work_id;
    let input = super::execution_tests::reserve(&f, work);
    let run = input.run.run_id.clone();
    let mut start = f
        .engine
        .claim_execution(
            &RunEngine::new(f.runtime.clone()),
            &crate::tools::registry::ToolRegistry::new(),
            input,
            vec![],
        )
        .unwrap()
        .unwrap();
    for phase in [RunPhase::Prepare, RunPhase::AgentLoop, RunPhase::Commit] {
        start.run.begin_step(phase).unwrap();
        start.run.complete_step().unwrap();
    }
    start.run.complete().await.unwrap();
    let before = f.view(work);
    let first = runtime.execution_detail(work, &run, 0, 2).unwrap();
    assert_eq!(first.run.work.unwrap().work_id, work);
    assert_eq!(
        first
            .steps
            .items
            .iter()
            .map(|s| s.step_id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    let second = runtime
        .execution_detail(work, &run, first.steps.next.unwrap(), 2)
        .unwrap();
    assert_eq!(
        second
            .steps
            .items
            .iter()
            .map(|s| s.step_id)
            .collect::<Vec<_>>(),
        vec![3]
    );
    assert!(second.steps.next.is_none());
    let foreign = f.create(CompletionPolicy::HumanReview);
    assert!(runtime.execution_detail(foreign, &run, 0, 2).is_err());
    assert_eq!(f.view(work), before);
    drop(start);
}
