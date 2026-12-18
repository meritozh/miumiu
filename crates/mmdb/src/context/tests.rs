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
        topic_id: None,
        event_id: event.into(),
        scope: Scope::Personal,
        kind,
        turn: TurnMark::once(TurnKind::Notice),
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
    store.db.search.clear(&mut clear).unwrap();
    for entry in store.parts.adjacency.iter() {
        clear.remove(&store.parts.adjacency, entry.unwrap().0);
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

#[test]
fn topic_history_search_and_checkpoints_isolate_sibling_topics_and_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("topic-context");
    let (a_pin, b_pin, cp_a_pin, cp_b_pin) = {
        let db = Database::create(&root).unwrap();
        let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();

        let mut in_a = history_input("s1", "ev-a1", HistoryKind::UserMessage);
        in_a.topic_id = Some("topic-a".into());
        let a1 = store
            .append_history(OperationId::new(), in_a, b"deploy migration alpha".as_slice())
            .unwrap();
        assert_eq!(a1.history_sequence, Some(1));

        let mut in_b = history_input("s1", "ev-b1", HistoryKind::UserMessage);
        in_b.topic_id = Some("topic-b".into());
        let b1 = store
            .append_history(OperationId::new(), in_b, b"deploy migration beta".as_slice())
            .unwrap();
        assert_eq!(b1.history_sequence, Some(2));

        let page = store.history("s1", 0, 10).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].topic_id(), Some("topic-a"));
        assert_eq!(page.entries[1].topic_id(), Some("topic-b"));

        let filtered = store
            .search_history(HistoryQuery {
                text: "migration".into(),
                session: Some("s1".into()),
                topic_id: Some("topic-a".into()),
                cursor: None,
                max_events: 10,
                max_bytes: 64 * 1024,
                limit: 10,
            })
            .unwrap();
        assert_eq!(filtered.matches.len(), 1);
        assert_eq!(filtered.matches[0].header.pin, a1.pin);

        let epoch = store.availability_epoch().unwrap();
        let cp_a = store
            .save_checkpoint(
                OperationId::new(),
                CheckpointInput {
                    scope: CheckpointScope::Topic {
                        topic_id: "topic-a".into(),
                    },
                    session: "s1".into(),
                    run: "run-1".into(),
                    history_sequence: 1,
                    expected_previous: None,
                    expected_availability_epoch: epoch,
                    sources: vec![a1.pin.clone()],
                    payload: json!({ "topic": "a" }),
                },
            )
            .unwrap();
        let cp_b = store
            .save_checkpoint(
                OperationId::new(),
                CheckpointInput {
                    scope: CheckpointScope::Topic {
                        topic_id: "topic-b".into(),
                    },
                    session: "s1".into(),
                    run: "run-2".into(),
                    history_sequence: 2,
                    expected_previous: None,
                    expected_availability_epoch: epoch,
                    sources: vec![b1.pin.clone()],
                    payload: json!({ "topic": "b" }),
                },
            )
            .unwrap();
        // A run checkpoint with the same id as a topic does not collide with the topic checkpoint.
        let cp_run = store
            .save_checkpoint(
                OperationId::new(),
                CheckpointInput {
                    scope: CheckpointScope::Run,
                    session: "s1".into(),
                    run: "topic-a".into(),
                    history_sequence: 1,
                    expected_previous: None,
                    expected_availability_epoch: epoch,
                    sources: vec![a1.pin.clone()],
                    payload: json!({ "run": "topic-a" }),
                },
            )
            .unwrap();
        assert_ne!(cp_a.pin, cp_run.pin);
        assert_eq!(
            store.latest_topic_checkpoint("s1", "topic-a").unwrap().unwrap().pin,
            cp_a.pin
        );
        assert_eq!(
            store.latest_topic_checkpoint("s1", "topic-b").unwrap().unwrap().pin,
            cp_b.pin
        );
        assert_eq!(
            store.latest_run_checkpoint("s1", "topic-a").unwrap().unwrap().pin,
            cp_run.pin
        );
        assert!(store.latest_checkpoint("s1").unwrap().is_none());

        // Child runs cannot save topic checkpoints.
        let mut child_access = ContextAccess::new("owner", Actor::Assistant);
        child_access.session = Some("s1".into());
        child_access.run = Some("child-run".into());
        child_access.parent_run = Some("run-1".into());
        let child_store = db.context(child_access).unwrap();
        assert!(matches!(
            child_store.save_checkpoint(
                OperationId::new(),
                CheckpointInput {
                    scope: CheckpointScope::Topic {
                        topic_id: "topic-a".into(),
                    },
                    session: "s1".into(),
                    run: "child-run".into(),
                    history_sequence: 1,
                    expected_previous: Some(cp_a.pin.clone()),
                    expected_availability_epoch: epoch,
                    sources: vec![a1.pin.clone()],
                    payload: json!({ "topic": "a-child" }),
                },
            ),
            Err(ContextError::AccessDenied)
        ));

        (a1.pin, b1.pin, cp_a.pin, cp_b.pin)
    };

    // Reopen and verify persistence + retraction invalidation.
    let db = Database::open(&root).unwrap();
    let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    let recovered_a = store.latest_topic_checkpoint("s1", "topic-a").unwrap().unwrap();
    assert_eq!(recovered_a.pin, cp_a_pin);
    assert_eq!(recovered_a.topic_id(), Some("topic-a"));
    assert_eq!(
        store.latest_topic_checkpoint("s1", "topic-b").unwrap().unwrap().pin,
        cp_b_pin
    );
    assert!(store.validate_current(&[cp_a_pin.clone()], None).is_ok());

    // Retracting the underlying original invalidates dependent topic checkpoints.
    store.retract(OperationId::new(), a_pin).unwrap();
    assert!(matches!(
        store.validate_current(&[cp_a_pin.clone()], None),
        Err(ContextError::Unavailable(_))
    ));
    assert!(matches!(
        store.read(&cp_a_pin),
        Err(ContextError::Unavailable(_))
    ));
    assert!(store.read(&b_pin).is_ok());
}

#[test]
fn database_era_and_digest_key_live_in_context_meta_and_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("content");
    let (era, pin, digest_key) = {
        let db = Database::create(&root).unwrap();
        let store = db.context(ContextAccess::new("owner", Actor::System)).unwrap();
        let pin = store
            .append_history(
                OperationId::new(),
                history_input("session", "kept", HistoryKind::UserMessage),
                b"kept bytes".as_slice(),
            )
            .unwrap()
            .pin;
        (db.era_id(), pin, store.db.digest_key)
    };
    let db = Database::open(&root).unwrap();
    assert_eq!(db.era_id(), era);
    let store = db.context(ContextAccess::new("owner", Actor::System)).unwrap();
    assert_eq!(store.db.digest_key, digest_key);
    // Chunk checksums are keyed by the digest key, so the read proves it survived.
    assert_eq!(store.read_payload(&pin, 0, 64).unwrap().bytes, b"kept bytes");
    assert!(store.parts.meta.get(crate::database::DATABASE_METADATA_KEY).unwrap().is_some());
    let old = crate::database::open_partition(
        &store.db.keyspace,
        crate::database::MEMORY_INDEX_PARTITION,
    )
    .unwrap();
    assert!(old.get(crate::database::DATABASE_METADATA_KEY).unwrap().is_none());
}

fn payload_chunks(store: &ContextStore<'_>, record: &ContextRef) -> usize {
    store.db.records.payloads.prefix(storage::table_key(record).into_bytes()).count()
}

#[test]
fn sweeping_an_ended_session_deletes_its_payloads_in_batches_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("sweep");
    let large = vec![b'x'; PAYLOAD_CHUNK_BYTES * 2 + 1];
    let (records, checkpoints, kept) = {
        let db = Database::create(&root).unwrap();
        let store = db.context(ContextAccess::new("owner", Actor::System)).unwrap();
        let mut records = Vec::new();
        for i in 0..4 {
            let body: &[u8] = if i == 0 { &large } else { b"small" };
            let input = history_input("idle", &format!("event-{i}"), HistoryKind::UserMessage);
            records.push(store.append_history(OperationId::new(), input, body).unwrap().pin);
        }
        let epoch = store.availability_epoch().unwrap();
        let mut checkpoints = Vec::new();
        let mut previous = None;
        for sequence in [2, 4] {
            let pin = store
                .save_checkpoint(
                    OperationId::new(),
                    CheckpointInput {
                        scope: CheckpointScope::Session,
                        session: "idle".into(),
                        run: "run".into(),
                        history_sequence: sequence,
                        expected_previous: previous.clone(),
                        expected_availability_epoch: epoch,
                        sources: Vec::new(),
                        payload: json!({ "summary": sequence }),
                    },
                )
                .unwrap()
                .pin;
            previous = Some(pin.clone());
            checkpoints.push(pin);
        }
        let kept = store
            .append_history(
                OperationId::new(),
                history_input("busy", "event", HistoryKind::UserMessage),
                b"kept".as_slice(),
            )
            .unwrap()
            .pin;
        assert_eq!(payload_chunks(&store, &records[0].record), 3);
        assert!(matches!(store.sweep_session("idle", 1), Err(ContextError::InvalidInput(_))));
        store.expire_session("idle").unwrap();
        assert!(matches!(store.sweep_session("idle", 0), Err(ContextError::InvalidInput(_))));
        assert_eq!(store.sweep_session("idle", 1).unwrap(), SweepProgress::More);
        assert_eq!(payload_chunks(&store, &records[0].record), 0);
        assert_eq!(payload_chunks(&store, &records[1].record), 1);
        (records, checkpoints, kept)
    };
    // The cursor is durable: a reopened store continues where the sweep stopped.
    let db = Database::open(&root).unwrap();
    let store = db.context(ContextAccess::new("owner", Actor::System)).unwrap();
    let mut calls = 0;
    while store.sweep_session("idle", 2).unwrap() == SweepProgress::More {
        calls += 1;
        assert!(calls < 10);
    }
    // Three history records and two checkpoints remained: two full batches, then the last.
    assert_eq!(calls, 2);
    for pin in records.iter().chain(&checkpoints) {
        assert_eq!(payload_chunks(&store, &pin.record), 0);
    }
    assert_eq!(payload_chunks(&store, &kept.record), 1);
    assert_eq!(store.sweep_session("idle", 2).unwrap(), SweepProgress::Done);
    // Purging after the sweep finished sweeps once more (to scrub headers);
    // the payloads are gone already.
    store.purge_session("idle").unwrap();
    while store.sweep_session("idle", 1024).unwrap() == SweepProgress::More {}
    for pin in records.iter().chain(&checkpoints) {
        assert_eq!(payload_chunks(&store, &pin.record), 0);
    }
    assert_eq!(store.read_payload(&kept, 0, 16).unwrap().bytes, b"kept");
}

#[test]
fn purging_a_session_erases_the_texts_of_its_memories_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("memory-purge")).unwrap();
    let store = db.context(ContextAccess::new("owner", Actor::System)).unwrap();
    let said = store
        .append_history(
            OperationId::new(),
            history_input("chat", "said", HistoryKind::UserMessage),
            b"I keep bees".as_slice(),
        )
        .unwrap()
        .pin;
    let input = |text: &str| MemoryInput {
        body: MemoryBody { class: MemoryClass::Personal, text: text.into(), origin: MemoryOrigin::Distilled },
        sources: vec![said.clone()],
    };
    let memory = store.save_memory(OperationId::new(), input("Keeps bees")).unwrap().pin;
    store.revise_memory(OperationId::new(), &memory.record, None, input("Keeps two hives")).unwrap();
    assert_eq!(payload_chunks(&store, &memory.record), 2);
    store.purge_session("chat").unwrap();
    // Before any sweep: the memory's revisions are erased in the tombstone batch.
    assert_eq!(payload_chunks(&store, &memory.record), 0);
    assert_eq!(store.head(&memory.record).unwrap().state, RecordState::Purged);
    assert!(store.list_memories(MemoryClass::Personal, None, 10).unwrap().memories.is_empty());
}
