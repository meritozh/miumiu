use super::super::{Actor, OperationId, RecordState, Scope, TemporalFacts};
use super::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

#[test]
fn current_sources_guard_keeps_retraction_after_the_protected_commit() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(MemoryDatabase::create_context(dir.path().join("context")).unwrap());
    let access = ContextAccess::new("owner", Actor::User);
    let context = db.context(access.clone()).unwrap();
    let pin = context
        .append_history(
            OperationId::new(),
            HistoryInput {
                sources: vec![],
                session: "session".into(),
                event_id: "request".into(),
                scope: Scope::Personal,
                kind: HistoryKind::UserMessage,
                media_type: "text/plain".into(),
                occurred_at_ms: 1,
                expected_sequence: None,
            },
            b"source".as_slice(),
        )
        .unwrap()
        .pin;
    let guard = context
        .validate_current_guard(std::slice::from_ref(&pin), None, Some(0))
        .unwrap();
    assert_eq!(guard.availability_epoch(), 0);

    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let other_db = db.clone();
    let other_pin = pin.clone();
    let thread = std::thread::spawn(move || {
        let context = other_db.context(access).unwrap();
        started_tx.send(()).unwrap();
        let result = context.retract(OperationId::new(), other_pin);
        done_tx.send(result).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(matches!(
        done_rx.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));

    // A real commit in a separate state root can complete under the guard.
    let state = crate::StateStore::open_path(
        dir.path().join("state"),
        0,
        &crate::StoreFormatDescriptor::new("guard-test-v1").unwrap(),
    )
    .unwrap();
    state
        .put("approval", "accepted", serde_json::json!({ "source": pin }))
        .unwrap();
    drop(guard);
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    thread.join().unwrap();
    assert!(state.get("approval", "accepted").unwrap().is_some());
    assert!(matches!(
        context.validate_current_guard(std::slice::from_ref(&pin), None, None),
        Err(ContextError::Unavailable(_))
    ));
    assert!(matches!(
        context.validate_current_guard(&[], None, Some(0)),
        Err(ContextError::AvailabilityConflict {
            expected: 0,
            actual: 1
        })
    ));
}

#[test]
fn current_sources_guard_rejects_stale_and_out_of_scope_sources_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let db = MemoryDatabase::create_context(dir.path().join("context")).unwrap();
    let context = db
        .context(ContextAccess::new("owner", Actor::User))
        .unwrap();
    let pin = context
        .append_history(
            OperationId::new(),
            HistoryInput {
                sources: vec![],
                session: "session".into(),
                event_id: "request".into(),
                scope: Scope::Personal,
                kind: HistoryKind::UserMessage,
                media_type: "text/plain".into(),
                occurred_at_ms: 1,
                expected_sequence: None,
            },
            b"source".as_slice(),
        )
        .unwrap()
        .pin;
    let other = db
        .context(ContextAccess::new("another-owner", Actor::System))
        .unwrap();
    assert!(matches!(
        other.validate_current_guard(std::slice::from_ref(&pin), None, None),
        Err(ContextError::AccessDenied)
    ));
    context.retract(OperationId::new(), pin.clone()).unwrap();
    assert!(matches!(
        context.validate_current_guard(std::slice::from_ref(&pin), None, None),
        Err(ContextError::Unavailable(_))
    ));
    assert!(matches!(
        context.validate_current_guard(&vec![pin; MAX_CONTEXT_SOURCES + 1], None, None),
        Err(ContextError::BudgetExceeded)
    ));
}

#[test]
fn committed_history_survives_a_lost_acknowledgement_without_duplication() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let operation = OperationId::new();
    let input = HistoryInput {
        sources: Vec::new(),
        session: "continuous-session".into(),
        event_id: "message-1".into(),
        scope: Scope::Personal,
        kind: HistoryKind::AssistantMessage,
        media_type: "text/plain".into(),
        occurred_at_ms: 1,
        expected_sequence: Some(0),
    };
    let expected = {
        let db = MemoryDatabase::create_context(&root).unwrap();
        let store = db
            .context(ContextAccess::new("owner", Actor::Assistant))
            .unwrap();
        store.parts.fail_commit_ack.store(true, Ordering::SeqCst);
        let error = store
            .append_history(operation, input.clone(), b"durable answer".as_slice())
            .unwrap_err();
        assert!(matches!(error, ContextError::CommitUnknown(id) if id == operation));
        store.operation_receipt(operation).unwrap().unwrap()
    };
    let db = MemoryDatabase::open_context(&root).unwrap();
    let store = db
        .context(ContextAccess::new("owner", Actor::Assistant))
        .unwrap();
    assert_eq!(
        store.operation_receipt(operation).unwrap(),
        Some(expected.clone())
    );
    assert_eq!(
        store
            .append_history(operation, input, b"durable answer".as_slice())
            .unwrap(),
        expected
    );
    assert_eq!(store.history_position("continuous-session").unwrap(), 1);
    assert_eq!(
        store
            .history("continuous-session", 0, 10)
            .unwrap()
            .entries
            .len(),
        1
    );
    assert_eq!(
        store.read_payload(&expected.pin, 0, 32).unwrap().bytes,
        b"durable answer"
    );
    assert_eq!(
        store.head(&expected.pin.record).unwrap().state,
        RecordState::Active
    );
    assert_eq!(store.recover_payloads(1, 1).unwrap().uploads_removed, 0);
}

#[test]
fn checksum_failure_is_reported_instead_of_returning_modified_source_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let db = MemoryDatabase::create_context(dir.path().join("context")).unwrap();
    let store = db
        .context(ContextAccess::new("owner", Actor::System))
        .unwrap();
    let receipt = store
        .append_history(
            OperationId::new(),
            HistoryInput {
                sources: Vec::new(),
                session: "session".into(),
                event_id: "message".into(),
                scope: Scope::Personal,
                kind: HistoryKind::UserMessage,
                media_type: "text/plain".into(),
                occurred_at_ms: 1,
                expected_sequence: None,
            },
            b"original".as_slice(),
        )
        .unwrap();
    let key = storage::payload_key(&receipt.pin, 0);
    let mut bytes = store.parts.payloads.get(&key).unwrap().unwrap().to_vec();
    bytes[32] ^= 1;
    store.parts.payloads.insert(key, bytes).unwrap();
    assert!(matches!(
        store.read_payload(&receipt.pin, 0, 32),
        Err(ContextError::Corrupt(_))
    ));
}

#[test]
fn assistant_cannot_retract_instruction_records_but_may_retract_others() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");

    let owner = MemoryDatabase::create_context(&root).unwrap();
    let user = owner
        .context(ContextAccess::new("owner", Actor::User))
        .unwrap();
    let type_pin = user
        .define_type(
            OperationId::new(),
            TypeDefinition {
                name: "note".into(),
                scope: Scope::Personal,
                kind: TypeKind::Object,
                properties: BTreeMap::from([(
                    "text".into(),
                    PropertyDefinition {
                        value_type: PropertyType::Text,
                        required: true,
                    },
                )]),
            },
        )
        .unwrap()
        .pin;
    let source = user
        .append_history(
            OperationId::new(),
            HistoryInput {
                sources: Vec::new(),
                session: "s".into(),
                event_id: "e".into(),
                scope: Scope::Personal,
                kind: HistoryKind::UserMessage,
                media_type: "text/plain".into(),
                occurred_at_ms: 1,
                expected_sequence: None,
            },
            b"source".as_slice(),
        )
        .unwrap()
        .pin;

    // A User authors an Instruction record.
    let instruction = user
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: type_pin.clone(),
                scope: Scope::Personal,
                properties: BTreeMap::from([("text".into(), json!("do the thing"))]),
                sources: vec![source.clone()],
                information: InformationKind::Instruction,
                temporal: TemporalFacts::observed_at(10),
            },
        )
        .unwrap()
        .pin;

    // An Assistant must NOT be able to retract the Instruction it could not
    // have authored.
    let assistant = owner
        .context(ContextAccess::new("owner", Actor::Assistant))
        .unwrap();
    assert!(matches!(
        assistant.retract(OperationId::new(), instruction.clone()),
        Err(ContextError::AccessDenied)
    ));
    assert_eq!(
        user.head(&instruction.record).unwrap().state,
        RecordState::Active
    );

    // The User can retract it.
    user.retract(OperationId::new(), instruction.clone())
        .unwrap();
    assert_eq!(
        user.head(&instruction.record).unwrap().state,
        RecordState::Retracted
    );

    // Assistant retraction stays allowed for non-Instruction records.
    let inference = assistant
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin,
                scope: Scope::Personal,
                properties: BTreeMap::from([("text".into(), json!("an inference"))]),
                sources: vec![source],
                information: InformationKind::Inference,
                temporal: TemporalFacts::observed_at(10),
            },
        )
        .unwrap()
        .pin;
    assistant
        .retract(OperationId::new(), inference.clone())
        .unwrap();
    assert_eq!(
        assistant.head(&inference.record).unwrap().state,
        RecordState::Retracted
    );
}

fn fresh_store() -> (tempfile::TempDir, ContextStore<'static>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let db = Box::leak(Box::new(MemoryDatabase::create_context(&root).unwrap()));
    let store = db
        .context(ContextAccess::new("owner", Actor::User))
        .unwrap();
    (dir, store)
}

fn object_type(store: &ContextStore, name: &str) -> RecordPin {
    store
        .define_type(
            OperationId::new(),
            TypeDefinition {
                name: name.into(),
                scope: Scope::Personal,
                kind: TypeKind::Object,
                properties: BTreeMap::from([(
                    "text".into(),
                    PropertyDefinition {
                        value_type: PropertyType::Text,
                        required: false,
                    },
                )]),
            },
        )
        .unwrap()
        .pin
}

fn relation_type(store: &ContextStore, name: &str) -> RecordPin {
    store
        .define_type(
            OperationId::new(),
            TypeDefinition {
                name: name.into(),
                scope: Scope::Personal,
                kind: TypeKind::Relation {
                    from_types: Vec::new(),
                    to_types: Vec::new(),
                },
                properties: BTreeMap::from([(
                    "text".into(),
                    PropertyDefinition {
                        value_type: PropertyType::Text,
                        required: false,
                    },
                )]),
            },
        )
        .unwrap()
        .pin
}

fn history_source(store: &ContextStore, session: &str, event: &str) -> RecordPin {
    store
        .append_history(
            OperationId::new(),
            HistoryInput {
                sources: Vec::new(),
                session: session.into(),
                event_id: event.into(),
                scope: Scope::Personal,
                kind: HistoryKind::UserMessage,
                media_type: "text/plain".into(),
                occurred_at_ms: 1,
                expected_sequence: None,
            },
            b"source".as_slice(),
        )
        .unwrap()
        .pin
}

#[test]
fn temporal_fields_distinguishable() {
    let (_dir, store) = fresh_store();
    let typ = object_type(&store, "note");
    let source = history_source(&store, "s", "e");
    let temporal = TemporalFacts {
        observed_at_ms: 1000,
        source_at_ms: Some(500),
        valid_from_ms: Some(2000),
        valid_to_ms: Some(9000),
    };
    let receipt = store
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: typ,
                scope: Scope::Personal,
                properties: BTreeMap::from([("text".into(), json!("t"))]),
                sources: vec![source],
                information: InformationKind::Observation,
                temporal,
            },
        )
        .unwrap();
    let header = store.head(&receipt.pin.record).unwrap();
    // recorded_at_ms (system write time) must differ from observed_at_ms.
    assert_ne!(header.recorded_at_ms, header.temporal.observed_at_ms);
    assert_eq!(header.temporal.observed_at_ms, 1000);
    assert_eq!(header.temporal.valid_from_ms, Some(2000));
    assert_eq!(header.temporal.valid_to_ms, Some(9000));
    // is_valid_at reasons only about the valid window + state.
    assert!(!header.is_valid_at(1500));
    assert!(header.is_valid_at(5000));
    assert!(!header.is_valid_at(9000));
}

#[test]
fn query_current_valid_filters_by_time_and_state() {
    let (_dir, store) = fresh_store();
    let typ = object_type(&store, "note");
    let source = history_source(&store, "s", "e");

    // Active, valid at now.
    let active = store
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: typ.clone(),
                scope: Scope::Personal,
                properties: BTreeMap::from([("text".into(), json!("active"))]),
                sources: vec![source.clone()],
                information: InformationKind::Observation,
                temporal: TemporalFacts::observed_at(1),
            },
        )
        .unwrap();
    // Not yet valid (valid window starts far in the future).
    let future = store
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: typ.clone(),
                scope: Scope::Personal,
                properties: BTreeMap::from([("text".into(), json!("future"))]),
                sources: vec![source.clone()],
                information: InformationKind::Observation,
                temporal: TemporalFacts {
                    observed_at_ms: 1,
                    source_at_ms: None,
                    valid_from_ms: Some(i64::MAX),
                    valid_to_ms: None,
                },
            },
        )
        .unwrap();
    // Retracted.
    let retracted = store
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: typ.clone(),
                scope: Scope::Personal,
                properties: BTreeMap::from([("text".into(), json!("retracted"))]),
                sources: vec![source],
                information: InformationKind::Observation,
                temporal: TemporalFacts::observed_at(1),
            },
        )
        .unwrap();
    store
        .retract(OperationId::new(), retracted.pin.clone())
        .unwrap();

    let current = store.query_current_valid(None, None, 100).unwrap();
    let ids: Vec<_> = current.iter().map(|r| r.header.pin.record.id).collect();
    assert!(ids.contains(&active.pin.record.id));
    assert!(!ids.contains(&future.pin.record.id));
    assert!(!ids.contains(&retracted.pin.record.id));
}

#[test]
fn rebuilding_postings_and_adjacency_from_heads_keeps_ranked_pins_and_paths() {
    let (_dir, store) = fresh_store();
    let ty = object_type(&store, "fact");
    let rel_ty = relation_type(&store, "near");
    let root = history_source(&store, "chat", "original");
    let input = |text| ObjectInput {
        type_pin: ty.clone(),
        scope: Scope::Personal,
        properties: BTreeMap::from([("text".into(), json!(text))]),
        sources: vec![root.clone()],
        information: InformationKind::Inference,
        temporal: TemporalFacts::observed_at(10),
    };
    let a = store
        .save_object(OperationId::new(), input("old token"))
        .unwrap()
        .pin;
    let a = store
        .revise_object(OperationId::new(), a, input("zircon"))
        .unwrap()
        .pin;
    let b = store
        .save_object(OperationId::new(), input("neighbor"))
        .unwrap()
        .pin;
    let edge = store
        .save_relation(
            OperationId::new(),
            RelationInput {
                type_pin: rel_ty,
                scope: Scope::Personal,
                from: a.record.clone(),
                to: b.record.clone(),
                properties: BTreeMap::new(),
                sources: vec![root],
                information: InformationKind::Inference,
                temporal: TemporalFacts::observed_at(10),
            },
        )
        .unwrap()
        .pin;
    let query = ContextQuery {
        text: "zircon".into(),
        seeds: vec![],
        valid_at_ms: None,
        budget: RecallBudget::default(),
    };
    let result = || {
        store
            .recall(query.clone())
            .unwrap()
            .hits
            .into_iter()
            .map(|h| (h.record.header.pin, h.path))
            .collect::<Vec<_>>()
    };
    let before = result();
    assert!(before.contains(&(b.clone(), vec![edge.clone()])));
    let mut clear = store.db.durable_batch();
    for part in [
        &store.parts.postings,
        &store.parts.record_terms,
        &store.parts.adjacency,
    ] {
        for entry in part.iter() {
            clear.remove(part, entry.unwrap().0);
        }
    }
    clear.commit().unwrap();
    assert!(result().is_empty());
    let mut rebuild = store.db.durable_batch();
    for pin in [a, b, edge] {
        let record = store.read(&pin).unwrap();
        let properties = match record.body {
            RecordBody::Object(p) | RecordBody::Relation(p) => p,
            _ => unreachable!(),
        };
        store
            .replace_postings(&mut rebuild, &record.header, Some(&properties))
            .unwrap();
        store
            .replace_adjacency(&mut rebuild, None, &record.header)
            .unwrap();
    }
    rebuild.commit().unwrap();
    assert_eq!(before, result());
}
