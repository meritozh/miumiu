use crate::{Actor, OperationId, RecordState, Scope};
use super::*;
use serde_json::json;
use std::sync::atomic::Ordering;

fn history_input(session: &str, event: &str, kind: HistoryKind) -> HistoryInput {
    HistoryInput {
        sources: Vec::new(),
        session: session.into(),
        event_id: event.into(),
        scope: Scope::Personal,
        kind,
        turn: TurnMark::once(TurnKind::Notice),
        media_type: "text/plain".into(),
        occurred_at_ms: 1,
        expected_sequence: None,
    }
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
fn history_search_stays_within_the_selected_session_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    {
        let db = Database::create(&root).unwrap();
        let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
        for (session, event) in [("s1", "a"), ("s2", "b"), ("s1", "c")] {
            store.append_history(
                OperationId::new(),
                history_input(session, event, HistoryKind::UserMessage),
                b"deploy migration".as_slice(),
            ).unwrap();
        }
    }
    let db = Database::open(&root).unwrap();
    let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    let found = store.search_history(HistoryQuery {
        text: "migration".into(),
        session: Some("s1".into()),
        cursor: None,
        max_events: 10,
        max_bytes: 64 * 1024,
        limit: 10,
    }).unwrap();
    let events: Vec<_> = found.matches.iter()
        .map(|hit| hit.header.history.as_ref().unwrap().event_id.as_str())
        .collect();
    assert_eq!(events, ["a", "c"]);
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
    // The evidence-memory and ontology keyspaces are gone from the format.
    for retired in ["memory_metadata_v1", "context_adjacency_v1", "artifact_snapshot_blobs_v1"] {
        assert!(!store.db.engine.keyspace_exists(retired), "{retired}");
    }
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
