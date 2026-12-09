use crate::memory::{MemoryQuery, RecallBudget};
use crate::{Actor, OperationId, RecordState, Scope, TemporalFacts};
use super::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

fn history_input(session: &str, event: &str, kind: HistoryKind) -> HistoryInput {
    HistoryInput {
        sources: Vec::new(),
        session: session.into(),
        event_id: event.into(),
        scope: Scope::Personal,
        kind,
        media_type: "text/plain".into(),
        occurred_at_ms: 1,
        expected_sequence: None,
    }
}

fn def(store: &crate::memory::ScopedMemory<'_>, name: &str, kind: TypeKind) -> RecordPin {
    store
        .define_type(
            OperationId::new(),
            TypeDefinition {
                name: name.into(),
                scope: Scope::Personal,
                kind,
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

#[test]
fn committed_history_survives_a_lost_acknowledgement_without_duplication() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let operation = OperationId::new();
    let mut input = history_input("continuous-session", "message-1", HistoryKind::AssistantMessage);
    input.expected_sequence = Some(0);
    let expected = {
        let db = Database::create(&root).unwrap();
        let store = db.context(ContextAccess::new("owner", Actor::Assistant)).unwrap();
        store.parts.fail_commit_ack.store(true, Ordering::SeqCst);
        let error = store
            .append_history(operation, input.clone(), b"durable answer".as_slice())
            .unwrap_err();
        assert!(matches!(error, ContextError::CommitUnknown(id) if id == operation));
        store.operation_receipt(operation).unwrap().unwrap()
    };
    let db = Database::open(&root).unwrap();
    let store = db.context(ContextAccess::new("owner", Actor::Assistant)).unwrap();
    assert_eq!(store.operation_receipt(operation).unwrap(), Some(expected.clone()));
    assert_eq!(
        store.append_history(operation, input, b"durable answer".as_slice()).unwrap(),
        expected
    );
    assert_eq!(store.history_position("continuous-session").unwrap(), 1);
    assert_eq!(store.history("continuous-session", 0, 10).unwrap().entries.len(), 1);
    assert_eq!(store.read_payload(&expected.pin, 0, 32).unwrap().bytes, b"durable answer");
    assert_eq!(store.head(&expected.pin.record).unwrap().state, RecordState::Active);
}

#[test]
fn checksum_failure_is_reported_instead_of_returning_modified_source_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("context")).unwrap();
    let store = db.context(ContextAccess::new("owner", Actor::System)).unwrap();
    let receipt = store
        .append_history(
            OperationId::new(),
            history_input("session", "message", HistoryKind::UserMessage),
            b"original".as_slice(),
        )
        .unwrap();
    let key = storage::payload_key(&receipt.pin, 0);
    let mut bytes = store.db.records.payloads.get(&key).unwrap().unwrap().to_vec();
    bytes[32] ^= 1;
    store.db.records.payloads.insert(key, bytes).unwrap();
    assert!(matches!(
        store.read_payload(&receipt.pin, 0, 32),
        Err(ContextError::Corrupt(_))
    ));
}

#[test]
fn rebuilding_postings_and_adjacency_from_heads_keeps_ranked_pins_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("context")).unwrap();
    let access = ContextAccess::new("owner", Actor::User);
    let store = db.context(access.clone()).unwrap();
    let memory = db.memory().scoped(access).unwrap();
    let ty = def(&memory, "fact", TypeKind::Object);
    let rel_ty = def(
        &memory,
        "near",
        TypeKind::Relation {
            from_types: Vec::new(),
            to_types: Vec::new(),
        },
    );
    let root = store
        .append_history(
            OperationId::new(),
            history_input("chat", "original", HistoryKind::UserMessage),
            b"source".as_slice(),
        )
        .unwrap()
        .pin;
    let obj = |text| ObjectInput {
        type_pin: ty.clone(),
        scope: Scope::Personal,
        properties: BTreeMap::from([("text".into(), json!(text))]),
        sources: vec![root.clone()],
        information: InformationKind::Inference,
        temporal: TemporalFacts::observed_at(10),
    };
    let a = memory.save_object(OperationId::new(), obj("old token")).unwrap().pin;
    let a = memory.revise_object(OperationId::new(), a, obj("zircon")).unwrap().pin;
    let b = memory.save_object(OperationId::new(), obj("neighbor")).unwrap().pin;
    let edge = memory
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
    let query = MemoryQuery {
        text: "zircon".into(),
        seeds: vec![],
        valid_at_ms: None,
        budget: RecallBudget::default(),
    };
    let result = || {
        memory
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
    for part in [&store.parts.postings, &store.parts.adjacency] {
        for entry in part.iter() {
            clear.remove(part, entry.unwrap().0);
        }
    }
    for entry in store.parts.meta.prefix([storage::TAG_RECORD_TERMS]) {
        clear.remove(&store.parts.meta, entry.unwrap().0);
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
        store.replace_postings(&mut rebuild, &record.header, Some(&properties)).unwrap();
        store.replace_adjacency(&mut rebuild, None, &record.header).unwrap();
    }
    rebuild.commit().unwrap();
    assert_eq!(before, result());
}
