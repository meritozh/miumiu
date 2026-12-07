use mmdb::context::{CheckpointInput, CheckpointScope, ContextAccess, HistoryInput, HistoryKind};
use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope};
use mmdb::{StateStore, StoreFormatDescriptor};
use super::{Boundary, DispatchStatus, ProductionRequest, WorkingContext};
use miumiu_contracts::working_context::{EventRef, Milestone};
use serde_json::json;
use std::{path::Path, sync::Arc};

fn open(dir: &Path, initial: bool) -> (Arc<MemoryDatabase>, Arc<StateStore>, WorkingContext) {
    let db = Arc::new(
        if initial {
            MemoryDatabase::create_context(dir.join("native"))
        } else {
            MemoryDatabase::open_context(dir.join("native"))
        }
        .unwrap(),
    );
    let state = Arc::new(
        StateStore::open_path(
            dir.join("state"),
            0,
            &StoreFormatDescriptor::new("test-state-v1").unwrap(),
        )
        .unwrap(),
    );
    let service = WorkingContext::with_trace(
        db.clone(),
        state.clone(),
        true,
        Arc::new(miumiu_contracts::log::TracingSink),
    )
    .unwrap();
    (db, state, service)
}

fn access(run: &str) -> ContextAccess {
    let mut a = ContextAccess::new("owner", Actor::System);
    a.run = Some(run.into());
    a.session = Some("session".into());
    a
}

fn request() -> ProductionRequest {
    ProductionRequest::capture(
        Some("private policy"),
        &["PRIVATE PROMPT"],
        &["TOOL SCHEMA"],
        2048,
    )
    .unwrap()
}

#[test]
fn persisted_source_roles_replay_redact_and_reject_foreign_or_revoked_sources() {
    let temp = tempfile::tempdir().unwrap();
    let a = access("run-1");
    let original = {
        let (db, state, service) = open(temp.path(), true);
        let ctx = db.context(a.clone()).unwrap();
        let original = ctx
            .append_history(
                OperationId::new(),
                HistoryInput {
                    sources: vec![],
                    session: "session".into(),
                    event_id: "input".into(),
                    scope: Scope::Personal,
                    kind: HistoryKind::UserMessage,
                    media_type: "text/plain".into(),
                    occurred_at_ms: 1,
                    expected_sequence: None,
                },
                "PRIVATE INPUT".as_bytes(),
            )
            .unwrap();
        let start = Boundary::Start {
            original: original.pin.clone(),
            goal: None,
            constraints: vec![],
        };
        service.apply(a.clone(), start.clone()).unwrap();
        service.apply(a.clone(), start.clone()).unwrap();
        assert_eq!(
            service.snapshot(a.clone(), None).unwrap().unwrap().revision,
            1
        );
        assert!(service.apply(access("other-run"), start).is_err());
        assert!(service
            .snapshot(access("other-run"), None)
            .unwrap()
            .is_none());
        let checkpoint=ctx.save_checkpoint(OperationId::new(),CheckpointInput{
            scope:CheckpointScope::Session,session:"session".into(),run:"run-1".into(),history_sequence:1,
            expected_previous:None,expected_availability_epoch:ctx.availability_epoch().unwrap(),sources:vec![original.pin.clone()],
            payload:json!({"goal":"PRIVATE GOAL","constraints":["bounded"],"progress":["done"],"next_step":"review"}),
        }).unwrap();
        service
            .apply(a.clone(), Boundary::Checkpoint(checkpoint.pin.clone()))
            .unwrap();
        let dispatch = service
            .observe(a.clone(), 1, request(), |payload| json!({"user":payload}))
            .unwrap();
        dispatch.finish(
            DispatchStatus::Succeeded,
            Some(json!({"input_tokens":47,"provider_raw":"PRIVATE RAW USAGE"})),
        );
        let dropped = service
            .observe(a.clone(), 2, request(), |payload| json!({"user":payload}))
            .unwrap();
        drop(dropped);
        service.close().unwrap();
        assert!(service.snapshot(a.clone(), None).is_err());
        let operational = serde_json::to_string(
            &state
                .scan_prefix("miumiu.working-context.v1", [], 20)
                .unwrap(),
        )
        .unwrap();
        assert!(!operational.contains("PRIVATE"));
        original.pin
    };
    let (db, _state, service) = open(temp.path(), false);
    assert_eq!(
        service.snapshot(a.clone(), None).unwrap().unwrap().revision,
        2
    );
    let recovered = service.view(a.clone(), None).unwrap().unwrap();
    let fields = recovered.confirmed_checkpoint.unwrap();
    assert_eq!(
        (fields.goal.as_str(), fields.next_step.as_str()),
        ("PRIVATE GOAL", "review")
    );
    assert_eq!(
        (fields.constraints, fields.progress),
        (vec!["bounded".to_owned()], vec!["done".to_owned()])
    );
    let records = service.recent_dispatches(a.clone()).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].status, DispatchStatus::Succeeded);
    assert!(records[0].candidate.is_some());
    assert_eq!(
        records[0].provider_usage.as_ref().unwrap()["input_tokens"],
        47
    );
    assert_eq!(records[1].status, DispatchStatus::Interrupted);
    assert_eq!(records[1].consecutive_prefix_stable, Some(true));
    assert!(!serde_json::to_string(&records).unwrap().contains("PRIVATE"));
    let mut user = a.clone();
    user.actor = Actor::User;
    db.context(user)
        .unwrap()
        .retract(OperationId::new(), original)
        .unwrap();
    assert!(service.snapshot(a.clone(), None).is_err());
    service
        .observe(a.clone(), 3, request(), |v| v)
        .unwrap()
        .finish(DispatchStatus::Succeeded, None);
    assert!(service
        .recent_dispatches(a.clone())
        .unwrap()
        .last()
        .unwrap()
        .candidate
        .is_none());
    service.close().unwrap();
}

#[test]
fn revision_ring_recycles_slots_without_touching_originals() {
    let temp = tempfile::tempdir().unwrap();
    let (db, _, service) = open(temp.path(), true);
    let a = access("ring");
    let ctx = db.context(a.clone()).unwrap();
    let append = |i: u64| {
        ctx.append_history(
            OperationId::new(),
            HistoryInput {
                sources: vec![],
                session: "session".into(),
                event_id: format!("event{i}"),
                scope: Scope::Personal,
                kind: HistoryKind::Notice,
                media_type: "text/plain".into(),
                occurred_at_ms: i as i64,
                expected_sequence: Some(i),
            },
            b"original".as_slice(),
        )
        .unwrap()
    };
    let first = append(0);
    service
        .apply(
            a.clone(),
            Boundary::Start {
                original: first.pin.clone(),
                goal: None,
                constraints: vec![],
            },
        )
        .unwrap();
    for i in 1..=12 {
        let r = append(i);
        service
            .apply(
                a.clone(),
                Boundary::Event(EventRef {
                    sequence: r.history_sequence.unwrap(),
                    kind: Milestone::Progress,
                    pin: r.pin,
                }),
            )
            .unwrap();
    }
    assert!(service.snapshot(a.clone(), Some(1)).unwrap().is_none());
    assert_eq!(
        service
            .snapshot(a.clone(), Some(6))
            .unwrap()
            .unwrap()
            .revision,
        6
    );
    let current = service.snapshot(a, None).unwrap().unwrap();
    assert_eq!(current.revision, 13);
    assert_eq!(current.recent.len(), 8);
    assert_eq!(
        ctx.read_payload(&first.pin, 0, 16).unwrap().bytes,
        b"original"
    );
    service.close().unwrap();
}
