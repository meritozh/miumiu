use mmdb::memory::{MemoryQuery, RecallBudget};
use mmdb::context::*;
use mmdb::{Actor, Database, OperationId, RecordState, Scope, TemporalFacts, DATABASE_FORMAT_ID};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime};

fn access(owner: &str) -> ContextAccess {
    ContextAccess::new(owner, Actor::System)
}

fn open_fresh(dir: &tempfile::TempDir, name: &str) -> Database {
    Database::create(dir.path().join(name)).unwrap()
}

#[test]
fn history_evidence_follows_source_visibility_after_reopen() {
    use mmdb::memory::{EvidenceClass, EvidenceLifecycle, MemoryError, NewEvidence, OperatorMemoryHit};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history-evidence");
    let db = Database::create(&root).unwrap();
    let owner = ContextAccess::new("owner", Actor::User);
    let context = db.context(owner.clone()).unwrap();
    let raw = source(&context, "original", "polished amber");
    let evidence = NewEvidence {
        class: EvidenceClass::UserAssertion,
        scope: Scope::Personal,
        temporal: TemporalFacts::observed_at(1),
        lifecycle: EvidenceLifecycle::Direct,
        text: "polished amber".into(),
    };
    assert!(matches!(
        db.memory()
            .scoped(ContextAccess::new("another-owner", Actor::User))
            .unwrap()
            .capture_history_evidence(OperationId::new(), raw.clone(), evidence.clone()),
        Err(MemoryError::Source(ContextError::AccessDenied))
    ));
    let operation = OperationId::new();
    let receipt = db.memory().scoped(owner).unwrap()
        .capture_history_evidence(operation, raw.clone(), evidence.clone()).unwrap();
    let recall = |db: &Database| {
        db.memory().scoped(ContextAccess::new("owner", Actor::Operator)).unwrap()
            .recall_for_operator(query("polished amber")).unwrap()
    };
    let recalled = recall(&db);
    assert!(matches!(recalled.hits.as_slice(), [OperatorMemoryHit::Evidence(citation)]
        if citation.evidence[0].original.as_ref() == Some(&raw)));
    let retracted = context.retract(OperationId::new(), raw.clone()).unwrap();
    assert!(recall(&db).hits.is_empty());
    assert!(db.memory().inspect_evidence(receipt.id).unwrap().unwrap().text.is_some());
    context.purge(OperationId::new(), retracted.pin).unwrap();
    drop(db);

    let reopened = Database::open(&root).unwrap();
    let record = reopened.memory().inspect_evidence(receipt.id).unwrap().unwrap();
    assert_eq!(record.header.original.as_ref(), Some(&raw));
    assert!(record.text.is_none());
    assert!(recall(&reopened).hits.is_empty());
    let memory = reopened.memory().scoped(ContextAccess::new("owner", Actor::User)).unwrap();
    assert_eq!(memory.capture_history_evidence(operation, raw.clone(), evidence.clone()).unwrap(), receipt);
    assert!(matches!(
        memory.capture_history_evidence(OperationId::new(), raw, evidence),
        Err(MemoryError::Source(ContextError::Unavailable(_)))
    ));
}

#[test]
fn one_recall_budget_covers_both_record_families_with_scope_isolation() {
    use mmdb::memory::{EvidenceClass, EvidenceLifecycle, NewEvidence, OperatorMemoryHit};

    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "operator-recall");
    let access = ContextAccess::new("owner", Actor::Operator);
    let stores = Stores::new(&db, access);
    let original = source(&stores, "seed", "amber reference");
    let ty = def_type(&stores, "note");
    let knowledge = stores.memory.save_object(
        OperationId::new(), object(&ty, &original, "amber explanation"),
    ).unwrap().pin;
    let author = db.memory().scoped(ContextAccess::new("owner", Actor::User)).unwrap();
    let evidence = author.capture_history_evidence(
        OperationId::new(), original.clone(),
        NewEvidence {
            class: EvidenceClass::UserAssertion,
            scope: Scope::Personal,
            temporal: TemporalFacts::observed_at(1),
            lifecycle: EvidenceLifecycle::Direct,
            text: "amber".into(),
        },
    ).unwrap();

    let result = stores.memory.recall_for_operator(query("amber")).unwrap();
    assert!(matches!(result.hits.as_slice(), [
        OperatorMemoryHit::Evidence(citation), OperatorMemoryHit::Knowledge(preview)
    ] if citation.evidence_ids == [evidence.id] && preview.pin == knowledge));
    let case = db.memory().inspect_recall_case(result.case_id).unwrap().unwrap();
    assert_eq!(case.candidates.len(), 1);

    let mut bounded = query("amber");
    bounded.budget.max_results = 1;
    assert_eq!(stores.memory.recall_for_operator(bounded).unwrap().hits.len(), 1);
    let mut one_candidate = query("amber");
    one_candidate.budget.max_candidates = 1;
    assert!(matches!(
        stores.memory.recall_for_operator(one_candidate.clone()).unwrap().hits.as_slice(),
        [OperatorMemoryHit::Evidence(citation)] if citation.evidence_ids == [evidence.id]
    ));
    let assistant = db.memory().scoped(ContextAccess::new("owner", Actor::Assistant)).unwrap();
    let recalled = assistant.recall(one_candidate).unwrap();
    assert_eq!(recalled.candidates_examined, 1);
    assert_eq!(recalled.hits[0].record.header.pin, knowledge);
    let other = db.memory().scoped(ContextAccess::new("different-owner", Actor::Operator)).unwrap();
    assert!(matches!(other.recall_for_operator(query("amber")).unwrap().hits.as_slice(),
        [OperatorMemoryHit::Evidence(_)]));

    drop(db);
    let reopened = Database::open(dir.path().join("operator-recall")).unwrap();
    let stores = Stores::new(&reopened, ContextAccess::new("owner", Actor::Operator));
    assert_eq!(stores.memory.recall_for_operator(query("amber")).unwrap().hits.len(), 2);
    stores.purge(OperationId::new(), original).unwrap();
    assert!(stores.memory.recall_for_operator(query("amber")).unwrap().hits.is_empty());
}

fn history_input(session: &str, event: &str) -> HistoryInput {
    HistoryInput {
        sources: Vec::new(),
        session: session.into(),
        topic_id: None,
        event_id: event.into(),
        scope: Scope::Personal,
        kind: HistoryKind::UserMessage,
        turn: TurnMark::once(TurnKind::Notice),
        media_type: "text/plain; charset=utf-8".into(),
        occurred_at_ms: 10,
        expected_sequence: None,
    }
}

struct Stores<'a> {
    context: ContextStore<'a>,
    memory: mmdb::memory::ScopedMemory<'a>,
}

impl<'a> Stores<'a> {
    fn new(db: &'a Database, access: ContextAccess) -> Self {
        Self {
            context: db.context(access.clone()).unwrap(),
            memory: db.memory().scoped(access).unwrap(),
        }
    }
}

impl<'a> std::ops::Deref for Stores<'a> {
    type Target = ContextStore<'a>;

    fn deref(&self) -> &Self::Target {
        &self.context
    }
}

fn source(context: &ContextStore<'_>, event: &str, text: &str) -> RecordPin {
    context
        .append_history(OperationId::new(), history_input("session-a", event), text.as_bytes())
        .unwrap()
        .pin
}

fn definition(name: &str) -> TypeDefinition {
    TypeDefinition {
        name: name.into(),
        scope: Scope::Personal,
        kind: TypeKind::Object,
        properties: BTreeMap::from([(
            "text".into(),
            PropertyDefinition {
                value_type: PropertyType::Text,
                required: true,
            },
        )]),
    }
}

fn def_type(context: &Stores<'_>, name: &str) -> RecordPin {
    context.memory.define_type(OperationId::new(), definition(name)).unwrap().pin
}

fn object(type_pin: &RecordPin, source: &RecordPin, text: &str) -> ObjectInput {
    ObjectInput {
        type_pin: type_pin.clone(),
        scope: Scope::Personal,
        properties: BTreeMap::from([("text".into(), json!(text))]),
        sources: vec![source.clone()],
        information: InformationKind::Inference,
        temporal: TemporalFacts::observed_at(10),
    }
}

fn query(text: &str) -> MemoryQuery {
    MemoryQuery {
        text: text.into(),
        seeds: Vec::new(),
        valid_at_ms: None,
        budget: RecallBudget::default(),
    }
}

fn relation(type_pin: &RecordPin, from: &RecordPin, to: &RecordPin, evidence: &RecordPin) -> RelationInput {
    RelationInput {
        type_pin: type_pin.clone(),
        scope: Scope::Personal,
        from: from.record.clone(),
        to: to.record.clone(),
        properties: BTreeMap::new(),
        sources: vec![evidence.clone()],
        information: InformationKind::Inference,
        temporal: TemporalFacts::observed_at(10),
    }
}

fn relation_type(context: &Stores<'_>, name: &str, object_type: &RecordPin) -> RecordPin {
    context.memory
        .define_type(
            OperationId::new(),
            TypeDefinition {
                name: name.into(),
                scope: Scope::Personal,
                kind: TypeKind::Relation {
                    from_types: vec![object_type.record.clone()],
                    to_types: vec![object_type.record.clone()],
                },
                properties: BTreeMap::new(),
            },
        )
        .unwrap()
        .pin
}

fn checkpoint_input(
    session: &str,
    run: &str,
    history_sequence: u64,
    epoch: u64,
    sources: Vec<RecordPin>,
) -> CheckpointInput {
    CheckpointInput {
        scope: CheckpointScope::Session,
        session: session.into(),
        run: run.into(),
        history_sequence,
        expected_previous: None,
        expected_availability_epoch: epoch,
        sources,
        payload: json!({"goal": "continue"}),
    }
}

#[test]
fn independent_harnesses_share_types_history_relations_and_temporal_fields_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let (paper, decision, link, type_pin, raw) = {
        let db = Database::create(&root).unwrap();
        let research = Stores::new(&db, access("owner"));
        let raw = source(
            &research,
            "original",
            "Research found a capacity constraint that affects the decision.",
        );
        let type_pin = def_type(&research, "research.observation");
        let mut paper_input = object(&type_pin, &raw, "capacity observation");
        paper_input.temporal = TemporalFacts {
            observed_at_ms: 1000,
            source_at_ms: Some(500),
            valid_from_ms: Some(2000),
            valid_to_ms: Some(9_000_000_000_000),
        };
        let paper = research.memory.save_object(OperationId::new(), paper_input).unwrap().pin;
        let header = research.head(&paper.record).unwrap();
        assert_ne!(header.recorded_at_ms, header.temporal.observed_at_ms);
        assert_eq!(header.temporal.observed_at_ms, 1000);
        assert_eq!(header.temporal.valid_from_ms, Some(2000));
        assert_eq!(header.temporal.valid_to_ms, Some(9_000_000_000_000));

        let decision = research.memory
            .save_object(OperationId::new(), object(&type_pin, &raw, "reconsider the target allocation"))
            .unwrap()
            .pin;
        let edge_type = relation_type(&research, "research.supports", &type_pin);
        let link = research.memory
            .save_relation(OperationId::new(), relation(&edge_type, &paper, &decision, &raw))
            .unwrap()
            .pin;
        (paper, decision, link, type_pin, raw)
    };
    let db = Database::open(&root).unwrap();
    let mut trader_access = access("owner");
    trader_access.actor = Actor::Assistant;
    trader_access.agent = Some("trading".into());
    trader_access.session = Some("session-b".into());
    let trading = Stores::new(&db, trader_access);
    assert_eq!(trading.memory.find_type(&Scope::Personal, "research.observation").unwrap().unwrap().0, type_pin);
    let recalled = trading.memory.recall(query("capacity")).unwrap();
    assert!(recalled.hits.iter().any(|h| h.record.header.pin == paper && h.matched_terms > 0));
    let indirect = recalled.hits.iter().find(|h| h.record.header.pin == decision).unwrap();
    assert_eq!(indirect.path, vec![link]);
    assert_eq!(indirect.record.header.information, InformationKind::Inference);
    assert_eq!(indirect.record.header.sources, vec![raw.clone()]);
    assert_eq!(
        String::from_utf8(trading.read_payload(&raw, 0, 256).unwrap().bytes).unwrap(),
        "Research found a capacity constraint that affects the decision."
    );
    assert_eq!(trading.history_position("session-a").unwrap(), 1);
    assert_eq!(trading.history_position("session-b").unwrap(), 0);
}

#[test]
fn source_scope_property_and_instruction_retraction_guards_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "context");
    let alice = Stores::new(&db, ContextAccess::new("alice", Actor::User));
    let bob = Stores::new(&db, access("bob"));
    let raw = source(&alice, "a", "Alice's evidence");
    let alice_type = def_type(&alice, "note");
    let bob_type = def_type(&bob, "note");

    assert!(matches!(bob.read(&raw), Err(ContextError::AccessDenied)));
    assert!(matches!(
        bob.memory.save_object(OperationId::new(), object(&bob_type, &raw, "copied")),
        Err(ContextError::AccessDenied)
    ));
    assert!(bob.memory.recall(query("Alice")).unwrap().hits.is_empty());

    let mut wrong_type = object(&alice_type, &raw, "test");
    wrong_type.properties.insert("text".into(), json!(42));
    assert!(matches!(alice.memory.save_object(OperationId::new(), wrong_type), Err(ContextError::InvalidInput(_))));

    let mut empty_sources = object(&alice_type, &raw, "test");
    empty_sources.sources.clear();
    assert!(matches!(alice.memory.save_object(OperationId::new(), empty_sources), Err(ContextError::InvalidInput(_))));

    let mut unknown_prop = object(&alice_type, &raw, "test");
    unknown_prop.properties.insert("undeclared".into(), json!("surprise"));
    assert!(matches!(alice.memory.save_object(OperationId::new(), unknown_prop), Err(ContextError::InvalidInput(_))));

    // Private sources cannot leak into Personal records.
    let private = Scope::Session(ulid::Ulid::new());
    let mut permitted = access("alice");
    permitted.scopes.push(private.clone());
    let all = Stores::new(&db, permitted);
    let mut priv_raw_in = history_input("private", "raw");
    priv_raw_in.scope = private.clone();
    let priv_raw = all.append_history(OperationId::new(), priv_raw_in, b"private fact".as_slice()).unwrap().pin;
    assert!(matches!(
        all.memory.save_object(OperationId::new(), object(&alice_type, &priv_raw, "leaked")),
        Err(ContextError::AccessDenied)
    ));
    let mut priv_obj = object(&alice_type, &priv_raw, "private fact");
    priv_obj.scope = private;
    let priv_pin = all.memory.save_object(OperationId::new(), priv_obj).unwrap().pin;
    let public = Stores::new(&db, access("alice"));
    assert!(matches!(public.read(&priv_pin), Err(ContextError::AccessDenied)));
    assert!(public.memory.recall(query("private")).unwrap().hits.is_empty());

    // Assistant cannot retract User Instructions, but may retract its own Inferences.
    let mut instr = object(&alice_type, &raw, "do the thing");
    instr.information = InformationKind::Instruction;
    let instruction = alice.memory.save_object(OperationId::new(), instr).unwrap().pin;
    let assistant = Stores::new(&db, ContextAccess::new("alice", Actor::Assistant));
    assert!(matches!(assistant.retract(OperationId::new(), instruction.clone()), Err(ContextError::AccessDenied)));
    assert_eq!(alice.head(&instruction.record).unwrap().state, RecordState::Active);
    alice.retract(OperationId::new(), instruction.clone()).unwrap();
    assert_eq!(alice.head(&instruction.record).unwrap().state, RecordState::Retracted);

    let inference = assistant.memory.save_object(OperationId::new(), object(&alice_type, &raw, "inf")).unwrap().pin;
    assistant.retract(OperationId::new(), inference.clone()).unwrap();
    assert_eq!(assistant.head(&inference.record).unwrap().state, RecordState::Retracted);
}

#[test]
fn complete_large_history_is_searchable_across_chunks_and_query_pages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let mut bytes = vec![b'x'; 2 * 1024 * 1024 + 31];
    let needle = "遗漏证据";
    let at = 64 * 1024 - 2;
    bytes[at..at + needle.len()].copy_from_slice(needle.as_bytes());
    let tail = b"TAIL_WITHOUT_CURATED_NOTE";
    let tail_at = bytes.len() - tail.len();
    bytes[tail_at..].copy_from_slice(tail);
    let pin = {
        let db = Database::create(&root).unwrap();
        db.context(access("owner"))
            .unwrap()
            .append_history(OperationId::new(), history_input("long", "large"), bytes.as_slice())
            .unwrap()
            .pin
    };
    let db = Database::open(&root).unwrap();
    let context = Stores::new(&db, access("owner"));
    let mut restored = Vec::new();
    let mut offset = 0;
    loop {
        let page = context.read_payload(&pin, offset, 65_537).unwrap();
        restored.extend_from_slice(&page.bytes);
        match page.next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(restored, bytes);
    for (text, expected_at) in [(needle, at), ("tail_without_curated_note", tail_at)] {
        let mut cursor = None;
        let mut found = Vec::new();
        for _ in 0..100 {
            let result = context
                .search_history(HistoryQuery {
                    text: text.into(),
                    session: None,
                    topic_id: None,
                    cursor,
                    max_events: 10,
                    max_bytes: 64 * 1024,
                    limit: 10,
                })
                .unwrap();
            assert!(result.bytes_examined <= 64 * 1024);
            found.extend(result.matches);
            cursor = result.cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].header.pin, pin);
        assert_eq!(found[0].byte_offset, expected_at as u64);
    }
}

#[test]
fn append_retries_and_concurrent_appends_preserve_identity_and_session_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(open_fresh(&dir, "context"));
    let context = Stores::new(&db, access("owner"));
    let operation = OperationId::new();
    let mut input = history_input("session", "first");
    input.expected_sequence = Some(0);
    let first = context.append_history(operation, input.clone(), b"first".as_slice()).unwrap();
    context
        .append_history(OperationId::new(), history_input("session", "second"), b"second".as_slice())
        .unwrap();
    assert_eq!(context.append_history(operation, input.clone(), b"first".as_slice()).unwrap(), first);
    input.expected_sequence = Some(2);
    assert_eq!(context.append_history(OperationId::new(), input.clone(), b"first".as_slice()).unwrap(), first);
    assert!(matches!(
        context.append_history(OperationId::new(), input, b"different".as_slice()),
        Err(ContextError::IdempotencyConflict)
    ));
    let page = context.history("session", 0, 1).unwrap();
    assert_eq!(page.entries[0].pin, first.pin);
    assert_eq!(page.next_sequence, Some(1));
    let second = context.history("session", 1, 1).unwrap();
    assert_eq!(second.entries[0].history.as_ref().unwrap().sequence, 2);
    assert!(second.next_sequence.is_none());
    assert_eq!(context.operation_receipt(operation).unwrap(), Some(first));

    let jobs: Vec<_> = (0..8)
        .map(|index| {
            let db = db.clone();
            std::thread::spawn(move || {
                db.context(access("owner"))
                    .unwrap()
                    .append_history(
                        OperationId::new(),
                        history_input("shared", &format!("event-{index}")),
                        format!("item-{index}").as_bytes(),
                    )
                    .unwrap()
            })
        })
        .collect();
    let positions: BTreeSet<_> = jobs.into_iter().map(|j| j.join().unwrap().history_sequence.unwrap()).collect();
    assert_eq!(positions, (1..=8).collect());
    assert_eq!(context.history("shared", 0, 100).unwrap().entries.len(), 8);
    let mut stale = history_input("shared", "stale");
    stale.expected_sequence = Some(0);
    assert!(matches!(
        context.append_history(OperationId::new(), stale, b"stale".as_slice()),
        Err(ContextError::HistoryConflict { expected: 0, actual: 8 })
    ));
}

#[test]
fn tool_call_and_result_pairing_follows_revisions_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "context");
    let store = Stores::new(&db, ContextAccess::new("owner", Actor::User));
    let raw = source(&store, "source", "old observation");
    let kind = def_type(&store, "test.revision-result");
    let old = store.memory.save_object(OperationId::new(), object(&kind, &raw, "old value")).unwrap().pin;

    let mut result_in = history_input("session-a", "result");
    result_in.kind = HistoryKind::ToolResult {
        call_id: "call-1".into(),
        outcome: ToolOutcome::Succeeded,
    };
    assert!(matches!(
        store.append_history(OperationId::new(), result_in.clone(), b"orphan".as_slice()),
        Err(ContextError::InvalidInput(_))
    ));

    let mut call_in = history_input("session-a", "call");
    call_in.kind = HistoryKind::ToolCall {
        message_id: None,
        call_id: "call-1".into(),
        tool_name: "context".into(),
    };
    call_in.sources = vec![old.clone()];
    let call = store.append_history(OperationId::new(), call_in, b"args".as_slice()).unwrap();
    let current = store.memory.revise_object(OperationId::new(), old, object(&kind, &raw, "new value")).unwrap().pin;
    assert!(store.read(&call.pin).is_ok());

    result_in.sources = vec![current.clone()];
    let result = store.append_history(OperationId::new(), result_in, b"done".as_slice()).unwrap();
    let res_header = store.read(&result.pin).unwrap().header;
    assert_eq!(res_header.sources, vec![call.pin.clone(), current.clone()]);
    assert_eq!(store.tool_history("session-a", "call-1").unwrap().1.unwrap().pin, result.pin);
    assert_eq!(store.read_payload(&result.pin, 0, 100).unwrap().bytes, b"done");

    store.purge(OperationId::new(), current).unwrap();
    assert!(matches!(store.read(&result.pin), Err(ContextError::Unavailable(_))));

    let mut c2_in = history_input("session-a", "call-2");
    c2_in.kind = HistoryKind::ToolCall {
        message_id: None,
        call_id: "call-2".into(),
        tool_name: "research".into(),
    };
    let c2 = store.append_history(OperationId::new(), c2_in, b"a2".as_slice()).unwrap();
    let mut r2_in = history_input("session-a", "result-2");
    r2_in.kind = HistoryKind::ToolResult {
        call_id: "call-2".into(),
        outcome: ToolOutcome::Succeeded,
    };
    let r2 = store.append_history(OperationId::new(), r2_in, b"r2".as_slice()).unwrap();
    store.purge(OperationId::new(), c2.pin).unwrap();
    assert!(matches!(store.read_payload(&r2.pin, 0, 10), Err(ContextError::Unavailable(_))));
}

#[test]
fn an_empty_unknown_result_settles_a_call_it_cannot_depend_on() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "context");
    let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    let call = |event: &str, call_id: &str, sources: Vec<RecordPin>| {
        let mut input = history_input("session-a", event);
        input.kind = HistoryKind::ToolCall { message_id: None, call_id: call_id.into(), tool_name: "echo".into() };
        input.sources = sources;
        store.append_history(OperationId::new(), input, b"args".as_slice()).unwrap()
    };
    let result = |event: &str, call_id: &str, outcome: ToolOutcome, payload: &[u8]| {
        let mut input = history_input("session-a", event);
        input.kind = HistoryKind::ToolResult { call_id: call_id.into(), outcome };
        store.append_history(OperationId::new(), input, payload)
    };

    // The call's source is purged: a result depending on it is refused, a
    // content-free unknown outcome pairs by identity alone.
    let raw = source(&store, "purged-source", "gone");
    call("purged-call", "purged", vec![raw.clone()]);
    store.purge(OperationId::new(), raw).unwrap();
    assert!(matches!(result("r1", "purged", ToolOutcome::EffectUnknown, b"{}"), Err(ContextError::Unavailable(_))));
    assert!(matches!(result("r2", "purged", ToolOutcome::FailedNoEffect, b""), Err(ContextError::Unavailable(_))));
    let settled = result("r3", "purged", ToolOutcome::EffectUnknown, b"").unwrap();
    assert!(store.read(&settled.pin).unwrap().header.sources.is_empty());
    assert!(store.read_payload(&settled.pin, 0, 1).unwrap().bytes.is_empty());
    assert_eq!(store.tool_history("session-a", "purged").unwrap().1.unwrap().pin, settled.pin);
    assert!(matches!(result("r4", "purged", ToolOutcome::EffectUnknown, b""), Err(ContextError::IdempotencyConflict)));

    // The call sits at the dependency depth limit: a result adding it as a
    // source exceeds the budget, a content-free unknown outcome does not.
    let mut pin = source(&store, "c0", "root");
    for depth in 1..=31 {
        let mut input = history_input("session-a", &format!("c{depth}"));
        input.sources = vec![pin];
        pin = store.append_history(OperationId::new(), input, b"link".as_slice()).unwrap().pin;
    }
    call("deep-call", "deep", vec![pin]);
    assert!(matches!(result("d1", "deep", ToolOutcome::EffectUnknown, b"{}"), Err(ContextError::BudgetExceeded)));
    let deep = result("d2", "deep", ToolOutcome::EffectUnknown, b"").unwrap();
    assert!(store.read(&deep.pin).unwrap().header.sources.is_empty());
    drop(store);
    drop(db);
    let reopened = Database::open(dir.path().join("context")).unwrap();
    let store = reopened.context(ContextAccess::new("owner", Actor::User)).unwrap();
    assert_eq!(store.tool_history("session-a", "deep").unwrap().1.unwrap().pin, deep.pin);
}

#[test]
fn revision_updates_postings_blocks_cycles_and_preserves_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let db = Database::create(&root).unwrap();
    let store = Stores::new(&db, access("owner"));
    let raw = source(&store, "raw", "A correction source");
    let kind = store.memory.define_type(OperationId::new(), TypeDefinition::note(Scope::Personal)).unwrap().pin;

    let a = store.memory.save_object(OperationId::new(), object(&kind, &raw, "obsolete claim")).unwrap().pin;
    let b = store.memory.save_object(OperationId::new(), object(&kind, &a, "dependent claim")).unwrap().pin;
    assert!(store.validate_current(std::slice::from_ref(&b), None).is_ok());

    for dep in [&a, &b] {
        let op = OperationId::new();
        assert!(matches!(
            store.memory.revise_object(op, a.clone(), object(&kind, dep, "circular revision")),
            Err(ContextError::InvalidInput(_))
        ));
        assert!(store.operation_receipt(op).unwrap().is_none());
        assert_eq!(store.head(&a.record).unwrap().pin, a);
    }

    let corrected = store.memory
        .revise_object(OperationId::new(), a.clone(), object(&kind, &raw, "corrected claim"))
        .unwrap()
        .pin;
    assert!(store.memory.recall(query("obsolete")).unwrap().hits.is_empty());
    assert_eq!(store.memory.recall(query("corrected")).unwrap().hits[0].record.header.pin, corrected);
    assert!(matches!(store.read(&a).unwrap().body, RecordBody::Object(ref p) if p["text"] == "obsolete claim"));
    assert!(matches!(
        store.memory.revise_object(OperationId::new(), a.clone(), object(&kind, &raw, "race")),
        Err(ContextError::RevisionConflict { .. })
    ));

    drop(store);
    drop(db);
    let reopened = Database::open(&root).unwrap();
    let store = Stores::new(&reopened, access("owner"));
    assert!(store.read(&b).is_ok());
    assert!(!store.memory.recall(query("dependent")).unwrap().hits.iter().any(|h| h.record.header.pin == b));
    assert!(matches!(store.validate_current(&[b], None), Err(ContextError::Unavailable(_))));

    store.retract(OperationId::new(), corrected.clone()).unwrap();
    assert!(store.memory.recall(query("corrected")).unwrap().hits.is_empty());
    assert_eq!(store.read(&corrected).unwrap().current_state, RecordState::Retracted);
}

#[test]
fn purge_and_copy_availability_plus_session_catalog_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let op = OperationId::new();
    let (raw, note, input, copy_pin) = {
        let db = Database::create(&root).unwrap();
        let store = Stores::new(&db, access("owner"));
        let raw = source(&store, "raw", "sensitive observation");
        let type_pin = def_type(&store, "note");
        let input = object(&type_pin, &raw, "sensitive inference");
        let note = store.memory.save_object(op, input.clone()).unwrap().pin;

        let mut copied = history_input("model-session", "model-request");
        copied.kind = HistoryKind::Notice;
        copied.sources = vec![raw.clone()];
        let copy = store.append_history(OperationId::new(), copied, b"copied secret".as_slice()).unwrap();
        assert!(store.read_payload(&copy.pin, 0, 100).is_ok());

        db.context(ContextAccess::new("owner", Actor::Operator))
            .unwrap()
            .purge(OperationId::new(), raw.clone())
            .unwrap();
        assert!(matches!(store.read(&note), Err(ContextError::Unavailable(_))));
        assert!(matches!(store.read_payload(&copy.pin, 0, 100), Err(ContextError::Unavailable(_))));
        (raw, note, input, copy.pin)
    };
    let db = Database::open(&root).unwrap();
    let store = Stores::new(&db, access("owner"));
    assert_eq!(store.memory.save_object(op, input).unwrap().pin, note);
    assert!(store.memory.recall(query("sensitive")).unwrap().hits.is_empty());
    for pin in [&raw, &note, &copy_pin] {
        assert!(matches!(store.read(pin), Err(ContextError::Unavailable(_))));
    }

    for i in 0..7 {
        store
            .append_history(OperationId::new(), history_input(&format!("session-{i}"), "in"), b"orig".as_slice())
            .unwrap();
    }
    let mut sessions = BTreeSet::new();
    let mut after = None;
    loop {
        let page = store.history_sessions(2, after.as_deref()).unwrap();
        for s in page.sessions {
            assert!(sessions.insert(s));
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(sessions.len(), 9);
    assert!(db.context(access("other")).unwrap().history_sessions(2, None).unwrap().sessions.is_empty());
    assert!(matches!(
        db.context(ContextAccess::new("owner", Actor::Assistant)).unwrap().history_sessions(2, None),
        Err(ContextError::AccessDenied)
    ));
}

#[test]
fn relationship_cycles_are_bounded_and_inactive_endpoints_are_excluded() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "context");
    let context = Stores::new(&db, access("owner"));
    let raw = source(&context, "raw", "source");
    let type_pin = def_type(&context, "note");
    let a = context.memory.save_object(OperationId::new(), object(&type_pin, &raw, "alpha")).unwrap().pin;
    let b = context.memory.save_object(OperationId::new(), object(&type_pin, &raw, "beta")).unwrap().pin;
    let rt = relation_type(&context, "research.supports", &type_pin);
    context.memory.save_relation(OperationId::new(), relation(&rt, &a, &b, &raw)).unwrap();
    context.memory.save_relation(OperationId::new(), relation(&rt, &b, &a, &raw)).unwrap();

    let result = context.memory.recall(query("alpha")).unwrap();
    assert_eq!(result.hits.iter().filter(|h| h.record.header.pin == b).count(), 1);
    assert!(result.edges_examined <= 512);
    let mut bounded = query("alpha");
    bounded.budget.max_candidates = 1;
    let result = context.memory.recall(bounded).unwrap();
    assert!(result.truncated);
    assert_eq!(result.hits.len(), 1);
    context.retract(OperationId::new(), b).unwrap();
    assert_eq!(context.memory.recall(query("alpha")).unwrap().hits.len(), 1);
}

#[test]
fn relation_pages_apply_direction_scope_time_and_type_filters_without_stalling() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "context");
    let private = Scope::Session(ulid::Ulid::new());
    let mut permitted = access("owner");
    permitted.scopes.push(private.clone());
    let all = Stores::new(&db, permitted);
    let raw = source(&all, "raw", "evidence");
    let type_pin = all.memory.define_type(OperationId::new(), TypeDefinition::note(Scope::Personal)).unwrap().pin;
    assert_eq!(all.memory.list_types(1, None).unwrap().definitions[0].0, type_pin);
    assert_eq!(all.memory.find_type(&Scope::Personal, "mmdb.note").unwrap().unwrap().0, type_pin);

    let a = all.memory.save_object(OperationId::new(), object(&type_pin, &raw, "alpha")).unwrap().pin;
    let b = all.memory.save_object(OperationId::new(), object(&type_pin, &raw, "beta")).unwrap().pin;
    let mut timed_in = object(&type_pin, &raw, "expired endpoint");
    timed_in.temporal.valid_to_ms = Some(20);
    let timed = all.memory.save_object(OperationId::new(), timed_in).unwrap().pin;
    let supports = relation_type(&all, "research.supports", &type_pin);
    let opposes = relation_type(&all, "research.opposes", &type_pin);
    let out = all.memory.save_relation(OperationId::new(), relation(&supports, &a, &b, &raw)).unwrap().pin;
    let incoming = all.memory.save_relation(OperationId::new(), relation(&supports, &b, &a, &raw)).unwrap().pin;
    all.memory.save_relation(OperationId::new(), relation(&opposes, &a, &b, &raw)).unwrap();
    all.memory.save_relation(OperationId::new(), relation(&supports, &a, &timed, &raw)).unwrap();
    let mut priv_link = relation(&supports, &a, &b, &raw);
    priv_link.scope = private;
    all.memory.save_relation(OperationId::new(), priv_link).unwrap();

    let public = Stores::new(&db, access("owner"));
    let mut req = RelationQuery {
        endpoint: a.record.clone(),
        direction: RelationDirection::Both,
        type_filter: Some(supports.record),
        valid_at_ms: Some(20),
        cursor: None,
        max_edges: 1,
        limit: 1,
    };
    let mut found = BTreeSet::new();
    let mut first_cursor = None;
    for pages in 1..=5 {
        let page = public.memory.relations(req.clone()).unwrap();
        assert!(page.edges_examined <= 1);
        found.extend(page.relations.into_iter().map(|r| r.header.pin));
        if pages == 1 {
            first_cursor = page.cursor.clone();
        }
        match page.cursor {
            Some(c) => req.cursor = Some(serde_json::from_value(serde_json::to_value(c).unwrap()).unwrap()),
            None => break,
        }
    }
    assert_eq!(found, BTreeSet::from([out.clone(), incoming.clone()]));
    req.cursor = None;
    req.max_edges = 10;
    req.direction = RelationDirection::Outgoing;
    assert_eq!(public.memory.relations(req.clone()).unwrap().relations[0].header.pin, out);
    req.cursor = first_cursor;
    req.direction = RelationDirection::Incoming;
    assert!(matches!(public.memory.relations(req.clone()), Err(ContextError::InvalidInput(_))));
    req.cursor = None;
    assert_eq!(public.memory.relations(req.clone()).unwrap().relations[0].header.pin, incoming);

    all.retract(OperationId::new(), b).unwrap();
    assert!(public.memory.relations(req).unwrap().relations.is_empty());
    let mut timed_q = query("alpha");
    timed_q.valid_at_ms = Some(20);
    assert_eq!(public.memory.recall(timed_q).unwrap().hits.len(), 1);
}

#[test]
fn reset_and_store_identity_isolate_context_eras() {
    use mmdb::store_format::{commit_reset, ResetPlan, ResetSafety, StoreEraId};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("context");
    let old = {
        let db = Database::create(&root).unwrap();
        source(&db.context(access("owner")).unwrap(), "old", "old source")
    };
    let other = Database::create(dir.path().join("other")).unwrap();
    assert!(matches!(other.context(access("owner")).unwrap().read(&old), Err(ContextError::AccessDenied)));

    let safety = ResetSafety::for_current_process(Vec::new()).unwrap();
    let plan = ResetPlan::build(
        std::slice::from_ref(&root),
        DATABASE_FORMAT_ID,
        SystemTime::now(),
        Duration::from_secs(60),
        &safety,
    )
    .unwrap();
    let receipt = commit_reset(&plan, plan.digest().as_str(), StoreEraId::new(), &[]).unwrap();
    let fresh_db = Database::open(&root).unwrap();
    let fresh = Stores::new(&fresh_db, access("owner"));
    assert_eq!(fresh.history_position("session-a").unwrap(), 0);
    assert!(matches!(fresh.read(&old), Err(ContextError::AccessDenied)));
    let prev = Database::open(receipt.quarantine_path()).unwrap();
    assert_eq!(prev.context(access("owner")).unwrap().read_payload(&old, 0, 32).unwrap().bytes, b"old source");
}

#[test]
fn source_validation_reserves_the_new_root_depth_and_aggregate_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let db = open_fresh(&tmp, "context");
    let store = Stores::new(&db, access("owner"));
    let root = source(&store, "source", "evidence");
    let kind = def_type(&store, "test.depth");
    let mut previous = root.clone();
    for _ in 0..32 {
        previous = store.memory.save_object(OperationId::new(), object(&kind, &previous, "depth")).unwrap().pin;
    }
    assert!(store.read(&previous).is_ok());
    let failed = OperationId::new();
    assert!(matches!(store.memory.save_object(failed, object(&kind, &previous, "too deep")), Err(ContextError::BudgetExceeded)));
    assert!(store.operation_receipt(failed).unwrap().is_none());
    let mut wide = object(&kind, &root, "wide");
    wide.sources = vec![root; 64];
    let wide = store.memory.save_object(OperationId::new(), wide).unwrap().pin;
    let mut too_wide = object(&kind, &wide, "too wide");
    too_wide.sources = vec![wide; 64];
    assert!(matches!(store.memory.save_object(OperationId::new(), too_wide), Err(ContextError::BudgetExceeded)));
    assert!(!store.memory.recall(query("depth")).unwrap().hits.is_empty());
}

#[test]
fn action_discovery_enforces_scope_authority_versions_and_conditions() {
    let d = tempfile::tempdir().unwrap();
    let db = open_fresh(&d, "db");
    let a = Scope::Session(ulid::Ulid::new());
    let b = Scope::Session(ulid::Ulid::new());
    let mut permitted = access("owner");
    permitted.scopes.extend([a.clone(), b.clone()]);
    let host = Stores::new(&db, permitted.clone());
    let other = Stores::new(&db, permitted);
    let raw = source(&host, "scope-evidence", "bounded");
    let t = def_type(&host, "example.task");
    let mut scoped = object(&t, &raw, "target");
    scoped.scope = b.clone();
    let scoped_target = host.memory.save_object(OperationId::new(), scoped).unwrap().pin;
    for scope in [a, b.clone(), Scope::Personal] {
        let allowed = scope == b || scope == Scope::Personal;
        let pin = host.memory
            .define_action(
                OperationId::new(),
                ActionDefinition {
                    name: "example.apply".into(),
                    description: "Apply the change".into(),
                    scope,
                    target_type: t.clone(),
                    inputs: BTreeMap::new(),
                    preconditions: vec![],
                    sources: vec![raw.clone()],
                },
            )
            .unwrap()
            .pin;
        assert_eq!(
            other.memory.actions_for(&scoped_target, 100, None).unwrap().actions.iter().any(|v| v.pin == pin),
            allowed
        );
    }

    let kind = def_type(&host, "pmo.milestone");
    let target = host.memory.save_object(OperationId::new(), object(&kind, &raw, "pending")).unwrap().pin;
    let action = ActionDefinition {
        name: "pmo.complete".into(),
        description: "Complete a pending milestone".into(),
        scope: Scope::Personal,
        target_type: kind.clone(),
        inputs: BTreeMap::from([(
            "text".into(),
            PropertyDefinition {
                value_type: PropertyType::Text,
                required: true,
            },
        )]),
        preconditions: vec![ActionCondition::Equals {
            property: "text".into(),
            value: json!("pending"),
        }],
        sources: vec![raw.clone()],
    };
    let assistant = Stores::new(&db, ContextAccess::new("owner", Actor::Assistant));
    let mut invalid = action.clone();
    invalid.preconditions = vec![ActionCondition::Equals {
        property: "text".into(),
        value: json!(false),
    }];
    assert!(matches!(assistant.memory.define_action(OperationId::new(), invalid), Err(ContextError::InvalidInput(_))));
    let action_pin = assistant.memory.define_action(OperationId::new(), action.clone()).unwrap().pin;
    let offers = assistant.memory.actions_for(&target, 10, None).unwrap();
    assert_eq!(offers.actions.len(), 1);
    assert!(offers.actions[0].preconditions_met);
    host.memory.revise_object(OperationId::new(), target.clone(), object(&kind, &raw, "done")).unwrap();
    assert!(host.memory.actions_for(&target, 10, None).is_err());
    let revised = assistant.memory
        .revise_action(
            OperationId::new(),
            action_pin.clone(),
            ActionDefinition {
                description: "A revised action".into(),
                ..action
            },
        )
        .unwrap();
    assert_eq!(revised.pin.revision, 2);
    assert!(host.read(&action_pin).is_ok());
}

#[test]
fn checkpoint_cas_epochs_redaction_and_child_runs_survive_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("context");
    let mut parent = ContextAccess::new("owner", Actor::Assistant);
    parent.session = Some("session-a".into());
    parent.run = Some("parent-run".into());
    let mut child = parent.clone();
    child.run = Some("child-run".into());
    child.parent_run = parent.run.clone();

    let (base, s1, c1, omitted, first) = {
        let db = Database::create(&path).unwrap();
        let store = Stores::new(&db, access("owner"));
        let omitted = source(&store, "earlier", "summarized but unlisted");
        let anchor = source(&store, "anchor", "committed parent history");
        let base = checkpoint_input("session-a", "parent-run", 2, store.availability_epoch().unwrap(), vec![anchor.clone()]);
        let s1 = db.context(parent.clone()).unwrap().save_checkpoint(OperationId::new(), base.clone()).unwrap().pin;
        assert!(db.context(parent.clone()).unwrap().save_checkpoint(OperationId::new(), base.clone()).is_err());
        let c1 = db
            .context(child.clone())
            .unwrap()
            .save_checkpoint(
                OperationId::new(),
                CheckpointInput {
                    scope: CheckpointScope::Run,
                    run: "child-run".into(),
                    ..base.clone()
                },
            )
            .unwrap()
            .pin;
        (base, s1, c1, omitted, anchor)
    };

    let s2 = {
        let db = Database::open(&path).unwrap();
        let store = Stores::new(&db, access("owner"));
        let p_store = Stores::new(&db, parent.clone());
        let c_store = Stores::new(&db, child.clone());
        assert_eq!(p_store.latest_checkpoint("session-a").unwrap().unwrap().pin, s1);
        let child_header = c_store.latest_run_checkpoint("session-a", "child-run").unwrap().unwrap();
        assert_eq!(child_header.pin, c1);
        assert_eq!(child_header.provenance.parent_run, child.parent_run);

        let op = OperationId::new();
        assert!(matches!(
            c_store.save_checkpoint(op, CheckpointInput { run: "child-run".into(), expected_previous: Some(s1.clone()), ..base.clone() }),
            Err(ContextError::AccessDenied)
        ));
        assert!(c_store.operation_receipt(op).unwrap().is_none());
        assert!(matches!(
            c_store.save_checkpoint(OperationId::new(), CheckpointInput { scope: CheckpointScope::Run, run: "child-run".into(), expected_previous: Some(s1.clone()), ..base.clone() }),
            Err(ContextError::InvalidInput(_))
        ));

        let old_epoch = store.availability_epoch().unwrap();
        let s2 = p_store
            .save_checkpoint(OperationId::new(), CheckpointInput { expected_previous: Some(s1), ..base.clone() })
            .unwrap()
            .pin;
        c_store
            .save_checkpoint(
                OperationId::new(),
                CheckpointInput {
                    scope: CheckpointScope::Run,
                    run: "child-run".into(),
                    expected_previous: Some(c1),
                    ..base
                },
            )
            .unwrap();
        // Retracting unlisted history hides older checkpoints; purging anchor also blocks old epochs.
        db.context(ContextAccess::new("owner", Actor::User)).unwrap().retract(OperationId::new(), omitted).unwrap();
        assert!(matches!(store.read(&s2), Err(ContextError::Unavailable(_))));
        db.context(ContextAccess::new("owner", Actor::User)).unwrap().purge(OperationId::new(), first).unwrap();
        assert!(p_store
            .save_checkpoint(
                OperationId::new(),
                CheckpointInput {
                    expected_previous: Some(s2.clone()),
                    expected_availability_epoch: old_epoch,
                    ..checkpoint_input("session-a", "parent-run", 2, old_epoch, vec![])
                },
            )
            .is_err());
        s2
    };

    let db = Database::open(&path).unwrap();
    assert_eq!(db.context(parent).unwrap().latest_checkpoint("session-a").unwrap().unwrap().pin, s2);
    assert_eq!(
        db.context(child).unwrap().latest_run_checkpoint("session-a", "child-run").unwrap().unwrap().checkpoint.unwrap().window,
        2
    );
}

#[test]
fn live_revision_keeps_historical_snapshots_and_old_copies_until_purge() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("context");
    let db = Database::create(&path).unwrap();
    let store = Stores::new(&db, access("owner"));
    let raw = source(&store, "original", "SQLite source text");
    let kind = def_type(&store, "test.history-snapshot");
    let note = store.memory.save_object(OperationId::new(), object(&kind, &raw, "initial conclusion")).unwrap().pin;
    let checkpoint = store
        .save_checkpoint(
            OperationId::new(),
            checkpoint_input("session-a", "run", 1, store.availability_epoch().unwrap(), vec![raw.clone(), note.clone()]),
        )
        .unwrap()
        .pin;
    let derived = store.memory.save_object(OperationId::new(), object(&kind, &checkpoint, "checkpoint-derived detail")).unwrap().pin;
    let changed = store.memory.revise_object(OperationId::new(), note.clone(), object(&kind, &raw, "revised conclusion")).unwrap().pin;

    assert!(store.validate_current(std::slice::from_ref(&checkpoint), None).is_err());
    assert!(store.validate_current(std::slice::from_ref(&derived), None).is_err());
    assert!(store.read(&checkpoint).is_ok());
    assert!(store.read(&derived).is_ok());

    // Copying historical object & type pins succeeds; purging object blocks its copy, while type copy remains readable.
    let mut copies = Vec::new();
    for (i, original) in [&note, &kind].into_iter().enumerate() {
        let payload = store.read_payload(original, 0, MAX_RECORD_BYTES).unwrap().bytes;
        let mut input = history_input("snapshot-session", &format!("copy-{i}"));
        input.kind = HistoryKind::Notice;
        input.sources = vec![original.clone()];
        let copy = store.append_history(OperationId::new(), input, payload.as_slice()).unwrap();
        assert_eq!(store.read_payload(&copy.pin, 0, MAX_RECORD_BYTES).unwrap().bytes, payload);
        copies.push((copy.pin, payload));
    }

    drop(store);
    drop(db);
    let db = Database::open(&path).unwrap();
    let store = Stores::new(&db, access("owner"));
    for pin in [&checkpoint, &derived, &copies[0].0, &copies[1].0] {
        assert!(store.read(pin).is_ok());
    }
    db.context(ContextAccess::new("owner", Actor::User)).unwrap().purge(OperationId::new(), changed).unwrap();
    assert!(matches!(store.read(&note), Err(ContextError::Unavailable(_))));
    assert!(matches!(store.read(&copies[0].0), Err(ContextError::Unavailable(_))));
    assert_eq!(store.read_payload(&copies[1].0, 0, MAX_RECORD_BYTES).unwrap().bytes, copies[1].1);

    let mut blocked = history_input("snapshot-session", "copy-after-purge");
    blocked.kind = HistoryKind::Notice;
    blocked.sources = vec![note.clone(), kind];
    blocked.expected_sequence = Some(2);
    let op = OperationId::new();
    assert!(matches!(
        store.append_history(op, blocked, copies[0].1.as_slice()),
        Err(ContextError::Unavailable(r)) if r == note.record
    ));
    assert!(store.operation_receipt(op).unwrap().is_none());

    // Purging root source hides checkpoint + derived record too.
    db.context(ContextAccess::new("owner", Actor::User)).unwrap().purge(OperationId::new(), raw).unwrap();
    for pin in [&checkpoint, &derived] {
        assert!(matches!(store.read(pin), Err(ContextError::Unavailable(_))));
    }
}

#[test]
fn current_sources_guard_blocks_retraction_and_enforces_epoch_and_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::create(dir.path().join("context")).unwrap());
    let user = ContextAccess::new("owner", Actor::User);
    let context = Stores::new(&db, user.clone());
    let pin = source(&context, "request", "source");
    let guard = context.validate_current_guard(std::slice::from_ref(&pin), None, Some(0)).unwrap();
    assert_eq!(guard.availability_epoch(), 0);

    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let other_db = db.clone();
    let other_pin = pin.clone();
    let thread = std::thread::spawn(move || {
        let context = Stores::new(&other_db, user);
        started_tx.send(()).unwrap();
        done_tx.send(context.retract(OperationId::new(), other_pin)).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(matches!(done_rx.recv_timeout(Duration::from_millis(50)), Err(mpsc::RecvTimeoutError::Timeout)));

    let state = mmdb::StateStore::open_path(
        dir.path().join("state"),
        0,
        &mmdb::StoreFormatDescriptor::new("guard-test-v1").unwrap(),
    )
    .unwrap();
    state.put("approval", "accepted", json!({ "source": pin })).unwrap();
    drop(guard);
    done_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    thread.join().unwrap();
    assert!(state.get("approval", "accepted").unwrap().is_some());

    let other = Stores::new(&db, access("another-owner"));
    assert!(matches!(other.validate_current_guard(std::slice::from_ref(&pin), None, None), Err(ContextError::AccessDenied)));
    assert!(matches!(context.validate_current_guard(std::slice::from_ref(&pin), None, None), Err(ContextError::Unavailable(_))));
    assert!(matches!(
        context.validate_current_guard(&[], None, Some(0)),
        Err(ContextError::AvailabilityConflict { expected: 0, actual: 1 })
    ));
    assert!(matches!(
        context.validate_current_guard(&vec![pin; MAX_CONTEXT_SOURCES + 1], None, None),
        Err(ContextError::BudgetExceeded)
    ));
}

#[test]
fn tight_budget_keeps_rare_evidence_in_english_and_chinese() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "context");
    let store = Stores::new(&db, access("owner"));
    let src = source(&store, "original", "项目需要考虑交易日窗口。");
    let kind = def_type(&store, "决策");
    for _ in 0..5 {
        store.memory.save_object(OperationId::new(), object(&kind, &src, "alpha 项目")).unwrap();
    }
    let text = format!("alpha zircon 默认使用交易日窗口 锆石 {}", "data ".repeat(5000));
    let target = store.memory.save_object(OperationId::new(), object(&kind, &src, &text)).unwrap().pin;
    for text in ["alpha zircon", "交易日 锆石"] {
        let broad = query(text);
        assert_eq!(store.memory.recall(broad.clone()).unwrap().hits[0].record.header.pin, target);
        let mut tight = broad;
        tight.budget.max_candidates = 2;
        let result = store.memory.recall(tight.clone()).unwrap();
        assert!(result.truncated);
        assert_eq!(result.candidates_examined, 2);
        assert!(result.hits.iter().any(|h| h.record.header.pin == target));
        let previews = store.memory.recall_previews(tight, 1024).unwrap();
        assert!(serde_json::to_vec(&previews).unwrap().len() <= 1024);
        let hit = previews.iter().find(|h| h.pin == target).unwrap();
        assert!(hit.truncated);
        assert_eq!(hit.sources, vec![src.clone()]);
        assert_eq!(
            store.read(&hit.pin).unwrap().header.payload.bytes,
            store.read(&target).unwrap().header.payload.bytes
        );
    }
}

fn run_store<'a>(db: &'a Database, run: Option<&str>, parent: Option<&str>) -> ContextStore<'a> {
    let mut access = access("owner");
    access.run = run.map(Into::into);
    access.parent_run = parent.map(Into::into);
    db.context(access).unwrap()
}

fn turn_record(event: &str, kind: HistoryKind, turn: TurnMark) -> HistoryInput {
    HistoryInput { kind, turn, ..history_input("turns", event) }
}

fn write(store: &ContextStore<'_>, input: HistoryInput) -> Result<WriteReceipt, ContextError> {
    store.append_history(OperationId::new(), input, b"payload".as_slice())
}

fn violation(result: Result<WriteReceipt, ContextError>) -> TurnViolation {
    match result {
        Err(ContextError::Turn(violation)) => violation,
        other => panic!("expected a turn violation, got {other:?}"),
    }
}

fn open(kind: TurnKind) -> TurnMark {
    TurnMark::Open { kind }
}

fn close(status: TurnStatus) -> TurnMark {
    TurnMark::Close { outcome: TurnOutcome::new(status) }
}

#[test]
fn a_record_continues_only_an_open_turn_of_its_run_or_its_parent() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "turns");
    let chat = run_store(&db, Some("chat"), None);
    let graph = run_store(&db, Some("graph"), Some("chat"));
    let notice = HistoryKind::Notice;

    // Nothing is open yet: neither the run nor its parent can be continued.
    assert_eq!(violation(write(&chat, turn_record("early", notice.clone(), TurnMark::Continue))), TurnViolation::NoOpenTurn);
    assert_eq!(violation(write(&graph, turn_record("early-child", notice.clone(), TurnMark::Continue))), TurnViolation::NoOpenTurn);
    assert!(matches!(
        write(&run_store(&db, None, None), turn_record("no-run", notice.clone(), TurnMark::Continue)),
        Err(ContextError::InvalidInput(_))
    ));

    write(&chat, turn_record("chat:user", HistoryKind::UserMessage, open(TurnKind::Chat))).unwrap();
    assert_eq!(violation(write(&chat, turn_record("again", HistoryKind::UserMessage, open(TurnKind::Chat)))), TurnViolation::AlreadyOpen);

    // The child run has no turn of its own and continues its parent's turn.
    let call = HistoryKind::ToolCall { call_id: "leaf".into(), tool_name: "search".into(), message_id: None };
    let call_receipt = write(&graph, turn_record("graph:call", call, TurnMark::Continue)).unwrap();
    let result = HistoryKind::ToolResult { call_id: "leaf".into(), outcome: ToolOutcome::Succeeded };
    let result_receipt = write(&graph, turn_record("graph:result", result, TurnMark::Continue)).unwrap();
    let call_header = chat.head(&call_receipt.pin.record).unwrap();
    let entry = call_header.history.unwrap();
    assert_eq!((entry.turn, entry.turn_run.as_deref()), (TurnMark::Continue, Some("chat")));
    assert_eq!(call_header.provenance.parent_run.as_deref(), Some("chat"));
    let calls = chat.turn_calls("turns", "chat", None, 10).unwrap();
    assert_eq!(calls.calls.len(), 1);
    assert_eq!(
        (calls.calls[0].call_id.as_str(), &calls.calls[0].call.pin, calls.calls[0].result.as_ref().map(|r| &r.pin)),
        ("leaf", &call_receipt.pin, Some(&result_receipt.pin))
    );
    assert!(chat.turn_calls("turns", "graph", None, 10).unwrap().calls.is_empty());

    // Only the opening run closes its turn; afterwards nothing continues it.
    assert_eq!(violation(write(&graph, turn_record("graph:close", notice.clone(), close(TurnStatus::Completed)))), TurnViolation::NoOpenTurn);
    let mut outcome = TurnOutcome::new(TurnStatus::Failed);
    outcome.error = Some("provider failed".into());
    outcome.elapsed_ms = Some(42);
    outcome.usage = Some(TurnUsage { input_tokens: 3, output_tokens: 4, total_tokens: 7, ..Default::default() });
    let closed = write(&chat, turn_record("chat:close", notice.clone(), TurnMark::Close { outcome: outcome.clone() })).unwrap();
    match chat.turn("turns", "chat").unwrap() {
        Some(TurnState::Closed(summary)) => assert_eq!(
            (summary.kind, summary.outcome, summary.opened_sequence, summary.closed_sequence),
            (TurnKind::Chat, outcome, 1, closed.history_sequence.unwrap())
        ),
        other => panic!("expected a closed turn, got {other:?}"),
    }
    assert_eq!(violation(write(&chat, turn_record("late", notice.clone(), TurnMark::Continue))), TurnViolation::NoOpenTurn);
    assert_eq!(violation(write(&graph, turn_record("late-child", notice.clone(), TurnMark::Continue))), TurnViolation::NoOpenTurn);
    assert_eq!(violation(write(&chat, turn_record("reopen", notice.clone(), open(TurnKind::Chat)))), TurnViolation::AlreadyClosed);
    assert_eq!(violation(write(&chat, turn_record("reclose", notice, close(TurnStatus::Completed)))), TurnViolation::NoOpenTurn);
    assert!(chat.open_turns(Some("turns"), None, 10).unwrap().turns.is_empty());

    let mut long = TurnOutcome::new(TurnStatus::Failed);
    long.error = Some("x".repeat(MAX_TURN_ERROR_BYTES + 1));
    let other = run_store(&db, Some("other"), None);
    write(&other, turn_record("other:open", HistoryKind::Notice, open(TurnKind::Tool))).unwrap();
    assert!(matches!(
        write(&other, turn_record("other:close", HistoryKind::Notice, TurnMark::Close { outcome: long })),
        Err(ContextError::InvalidInput(_))
    ));
}

#[test]
fn several_runs_hold_open_turns_in_one_session_and_recovery_lists_them_all() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "turns");
    let first = run_store(&db, Some("first"), None);
    let second = run_store(&db, Some("second"), None);
    let agent = run_store(&db, Some("agent"), Some("graph"));
    write(&first, turn_record("first:user", HistoryKind::UserMessage, open(TurnKind::Chat))).unwrap();
    write(&second, turn_record("second:work", HistoryKind::Notice, open(TurnKind::Work))).unwrap();
    write(&agent, turn_record("agent:user", HistoryKind::UserMessage, open(TurnKind::Agent))).unwrap();
    // Each run continues its own turn while the others stay open.
    write(&second, turn_record("second:step", HistoryKind::Notice, TurnMark::Continue)).unwrap();
    write(&first, turn_record("first:step", HistoryKind::Notice, TurnMark::Continue)).unwrap();
    let elsewhere = HistoryInput { session: "elsewhere".into(), ..turn_record("first:elsewhere", HistoryKind::UserMessage, open(TurnKind::Chat)) };
    write(&first, elsewhere).unwrap();

    let in_session = first.open_turns(Some("turns"), None, 10).unwrap();
    let runs: Vec<_> = in_session.turns.iter().map(|t| (t.run.as_str(), t.kind, t.parent_run.as_deref())).collect();
    assert_eq!(runs, vec![("agent", TurnKind::Agent, Some("graph")), ("first", TurnKind::Chat, None), ("second", TurnKind::Work, None)]);
    let page = first.open_turns(None, None, 2).unwrap();
    let rest = first.open_turns(None, page.next.as_ref(), 2).unwrap();
    let all: Vec<_> = page.turns.iter().chain(&rest.turns).map(|t| (t.session.as_str(), t.run.as_str())).collect();
    // Keys order sessions by length-prefixed identity, so "turns" precedes "elsewhere".
    assert_eq!(all, vec![("turns", "agent"), ("turns", "first"), ("turns", "second"), ("elsewhere", "first")]);
    assert!(rest.next.is_none());
    let user = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    assert!(matches!(user.open_turns(None, None, 10), Err(ContextError::AccessDenied)));

    write(&second, turn_record("second:close", HistoryKind::Notice, close(TurnStatus::Interrupted))).unwrap();
    assert!(matches!(first.turn("turns", "first").unwrap(), Some(TurnState::Open(_))));
    assert!(matches!(first.turn("turns", "second").unwrap(), Some(TurnState::Closed(_))));
    assert!(first.turn("turns", "never").unwrap().is_none());
}

#[test]
fn a_once_record_is_a_whole_turn_and_retries_replay_after_a_close() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "turns");
    let notice = HistoryKind::Notice;
    // A run-less writer and a run without an open turn may write standalone records,
    // repeatedly, and they leave no turn state behind.
    let anonymous = run_store(&db, None, None);
    write(&anonymous, turn_record("anon-1", notice.clone(), TurnMark::once(TurnKind::Notice))).unwrap();
    let content = run_store(&db, Some("content"), None);
    let once = write(&content, turn_record("content-1", notice.clone(), TurnMark::once(TurnKind::Notice))).unwrap();
    write(&content, turn_record("content-2", notice.clone(), TurnMark::once(TurnKind::Notice))).unwrap();
    assert!(content.turn("turns", "content").unwrap().is_none());
    assert_eq!(content.head(&once.pin.record).unwrap().history.unwrap().turn_run.as_deref(), Some("content"));

    let chat = run_store(&db, Some("chat"), None);
    let open_input = turn_record("chat:user", HistoryKind::UserMessage, open(TurnKind::Chat));
    let open_operation = OperationId::new();
    let opened = chat.append_history(open_operation, open_input.clone(), b"payload".as_slice()).unwrap();
    assert_eq!(violation(write(&chat, turn_record("chat:once", notice.clone(), TurnMark::once(TurnKind::Notice)))), TurnViolation::AlreadyOpen);
    let step = turn_record("chat:step", notice.clone(), TurnMark::Continue);
    let step_operation = OperationId::new();
    let stepped = chat.append_history(step_operation, step.clone(), b"payload".as_slice()).unwrap();
    write(&chat, turn_record("chat:close", notice.clone(), close(TurnStatus::Completed))).unwrap();

    // Retrying a committed event, by operation or by event identity, returns its
    // original receipt even though its turn has closed since.
    assert_eq!(chat.append_history(step_operation, step.clone(), b"payload".as_slice()).unwrap(), stepped);
    assert_eq!(write(&chat, step.clone()).unwrap(), stepped);
    assert_eq!(chat.append_history(open_operation, open_input.clone(), b"payload".as_slice()).unwrap(), opened);
    assert_eq!(write(&chat, open_input).unwrap(), opened);
    assert!(matches!(chat.append_history(OperationId::new(), step, b"changed".as_slice()), Err(ContextError::IdempotencyConflict)));
    // After its turn closed, the run may still add standalone records.
    write(&chat, turn_record("chat:late", notice, TurnMark::once(TurnKind::Notice))).unwrap();
}

fn record_in(store: &ContextStore<'_>, session: &str, event: &str, text: &str, sources: Vec<RecordPin>) -> RecordPin {
    let input = HistoryInput { sources, ..history_input(session, event) };
    store.append_history(OperationId::new(), input, text.as_bytes()).unwrap().pin
}

fn text_query(text: &str, session: Option<&str>) -> HistoryQuery {
    HistoryQuery {
        text: text.into(),
        session: session.map(Into::into),
        topic_id: None,
        cursor: None,
        max_events: 100,
        max_bytes: 64 * 1024,
        limit: 10,
    }
}

fn inactive(result: Result<WriteReceipt, ContextError>) -> SessionState {
    match result {
        Err(ContextError::SessionInactive { state, .. }) => state,
        other => panic!("expected an inactive session, got {other:?}"),
    }
}

#[test]
fn an_ended_session_refuses_new_records_but_replays_committed_ones() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "ended");
    let store = db.context(access("owner")).unwrap();
    let operation = OperationId::new();
    let committed = store
        .append_history(operation, history_input("idle", "first"), b"first words".as_slice())
        .unwrap();
    assert_eq!(store.session_state("idle").unwrap(), SessionState::Active);

    let epoch = store.availability_epoch().unwrap();
    let expired = store.expire_session("idle").unwrap();
    assert!(matches!(expired, SessionState::Expired { .. }));
    assert_eq!(store.session_state("idle").unwrap(), expired);
    // The state change takes a position of its own; expiry leaves the epoch alone.
    assert_eq!(store.history_position("idle").unwrap(), 2);
    assert_eq!(store.availability_epoch().unwrap(), epoch);
    assert_eq!(store.expire_session("idle").unwrap(), expired);
    assert_eq!(store.history_position("idle").unwrap(), 2);

    assert!(matches!(
        inactive(store.append_history(OperationId::new(), history_input("idle", "later"), b"x".as_slice())),
        SessionState::Expired { .. }
    ));
    assert_eq!(
        store.append_history(operation, history_input("idle", "first"), b"first words".as_slice()).unwrap(),
        committed
    );
    assert!(matches!(
        store.save_checkpoint(OperationId::new(), checkpoint_input("idle", "run", 1, epoch, vec![])),
        Err(ContextError::SessionInactive { state: SessionState::Expired { .. }, .. })
    ));

    // An expired session can still be purged; a purged one never expires.
    let purged = store.purge_session("idle").unwrap();
    assert!(matches!(purged, SessionState::Purged { .. }));
    assert_eq!(store.history_position("idle").unwrap(), 3);
    assert_eq!(store.availability_epoch().unwrap(), epoch + 1);
    assert_eq!(store.purge_session("idle").unwrap(), purged);
    assert_eq!((store.history_position("idle").unwrap(), store.availability_epoch().unwrap()), (3, epoch + 1));
    assert!(matches!(
        store.expire_session("idle"),
        Err(ContextError::SessionInactive { state: SessionState::Purged { .. }, .. })
    ));
    assert!(matches!(
        inactive(store.append_history(OperationId::new(), history_input("idle", "again"), b"x".as_slice())),
        SessionState::Purged { .. }
    ));

    // A session that never had history ends too, and stays closed to writes.
    assert!(matches!(store.expire_session("empty").unwrap(), SessionState::Expired { .. }));
    assert_eq!(store.history_position("empty").unwrap(), 1);
    assert!(matches!(
        inactive(store.append_history(OperationId::new(), history_input("empty", "late"), b"x".as_slice())),
        SessionState::Expired { .. }
    ));

    // A model cannot end a session, and a session-bound handle only its own.
    let model = db.context(ContextAccess::new("owner", Actor::Assistant)).unwrap();
    assert!(matches!(model.purge_session("other"), Err(ContextError::AccessDenied)));
    let mut bound = access("owner");
    bound.session = Some("mine".into());
    assert!(matches!(db.context(bound).unwrap().expire_session("other"), Err(ContextError::AccessDenied)));

    drop(store);
    drop(db);
    let reopened = Database::open(temp.path().join("ended")).unwrap();
    assert_eq!(reopened.context(access("owner")).unwrap().session_state("idle").unwrap(), purged);
}

#[test]
fn an_expired_session_keeps_its_records_available_without_their_content() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "expired");
    let store = db.context(access("owner")).unwrap();
    let original = record_in(&store, "old", "said", "alpha original", Vec::new());
    let epoch = store.availability_epoch().unwrap();
    let checkpoint = store
        .save_checkpoint(OperationId::new(), checkpoint_input("old", "run", 1, epoch, vec![original.clone()]))
        .unwrap()
        .pin;
    let copy = record_in(&store, "new", "copied", "alpha copy", vec![original.clone()]);

    store.expire_session("old").unwrap();
    // Before any sweep, the originals already read as expired.
    assert!(matches!(store.read_payload(&original, 0, 64), Err(ContextError::Expired(r)) if r == original.record));
    assert!(matches!(store.read(&checkpoint), Err(ContextError::Expired(_))));
    assert!(matches!(store.read(&original).unwrap().body, RecordBody::History(_)));
    // Dependents stay available and current; the originals stay current sources.
    assert_eq!(store.read_payload(&copy, 0, 64).unwrap().bytes, b"alpha copy");
    store.validate_current(&[copy.clone(), original.clone()], None).unwrap();
    record_in(&store, "new", "cites-expired", "still cites it", vec![original.clone()]);

    let found = store.search_history(text_query("alpha", None)).unwrap();
    assert_eq!(found.matches.iter().map(|m| m.header.pin.clone()).collect::<Vec<_>>(), vec![copy.clone()]);
    assert!(store.search_history(text_query("alpha", Some("old"))).unwrap().matches.is_empty());

    while store.sweep_session("old", 1).unwrap() == SweepProgress::More {}
    assert!(matches!(store.read_payload(&original, 0, 64), Err(ContextError::Expired(_))));
    assert_eq!(store.read_payload(&copy, 0, 64).unwrap().bytes, b"alpha copy");
}

#[test]
fn purging_a_session_withdraws_its_records_and_what_depends_on_them() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "purged");
    let store = db.context(access("owner")).unwrap();
    let original = record_in(&store, "withdrawn", "said", "beta original", Vec::new());
    let copy = record_in(&store, "other", "copied", "beta copy", vec![original.clone()]);
    let unrelated = record_in(&store, "other", "own", "beta unrelated", Vec::new());

    store.purge_session("withdrawn").unwrap();
    assert!(matches!(
        store.history("withdrawn", 0, 10),
        Err(ContextError::SessionInactive { state: SessionState::Purged { .. }, .. })
    ));
    for pin in [&original, &copy] {
        assert!(matches!(store.read_payload(pin, 0, 64), Err(ContextError::Unavailable(_))));
        assert!(matches!(store.read(pin), Err(ContextError::Unavailable(_))));
        assert!(matches!(store.validate_current(std::slice::from_ref(pin), None), Err(ContextError::Unavailable(_))));
    }
    assert_eq!(store.read_payload(&unrelated, 0, 64).unwrap().bytes, b"beta unrelated");
    assert!(matches!(
        store.append_history(
            OperationId::new(),
            HistoryInput { sources: vec![original], ..history_input("other", "cites-purged") },
            b"x".as_slice(),
        ),
        Err(ContextError::Unavailable(_))
    ));
    let found = store.search_history(text_query("beta", None)).unwrap();
    assert_eq!(found.matches.iter().map(|m| m.header.pin.clone()).collect::<Vec<_>>(), vec![unrelated]);
}

#[test]
fn a_session_with_an_open_turn_cannot_end() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "open-turn");
    let chat = run_store(&db, Some("chat"), None);
    write(&chat, turn_record("ask", HistoryKind::UserMessage, open(TurnKind::Chat))).unwrap();
    let store = db.context(access("owner")).unwrap();
    for result in [store.expire_session("turns"), store.purge_session("turns")] {
        assert!(matches!(result, Err(ContextError::TurnStillOpen(open)) if open.run == "chat"));
    }
    assert_eq!(store.session_state("turns").unwrap(), SessionState::Active);
    write(&chat, turn_record("done", HistoryKind::AssistantMessage, close(TurnStatus::Completed))).unwrap();
    assert!(matches!(store.expire_session("turns").unwrap(), SessionState::Expired { .. }));
}

fn memory_input(class: MemoryClass, origin: MemoryOrigin, text: &str, sources: Vec<RecordPin>) -> MemoryInput {
    MemoryInput { body: MemoryBody { class, text: text.into(), origin }, sources }
}

fn distilled(class: MemoryClass, text: &str, sources: Vec<RecordPin>) -> MemoryInput {
    memory_input(class, MemoryOrigin::Distilled, text, sources)
}

/// A tool call and its result in `session`, returning the result.
fn tool_result(store: &ContextStore<'_>, session: &str, call_id: &str, text: &str) -> RecordPin {
    let call = HistoryKind::ToolCall { call_id: call_id.into(), tool_name: "web_fetch".into(), message_id: None };
    let input = HistoryInput { kind: call, ..history_input(session, &format!("{call_id}:call")) };
    store.append_history(OperationId::new(), input, b"{}".as_slice()).unwrap();
    let result = HistoryKind::ToolResult { call_id: call_id.into(), outcome: ToolOutcome::Succeeded };
    let input = HistoryInput { kind: result, ..history_input(session, &format!("{call_id}:result")) };
    store.append_history(OperationId::new(), input, text.as_bytes()).unwrap().pin
}

fn listed(store: &ContextStore<'_>, class: MemoryClass) -> Vec<MemoryRecord> {
    store.list_memories(class, None, 100).unwrap().memories
}

/// Lets the next write take a later millisecond, which orders memory revisions.
fn tick() {
    std::thread::sleep(Duration::from_millis(3));
}

#[test]
fn memories_take_only_history_sources_and_never_serve_as_one() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "memory-sources");
    let stores = Stores::new(&db, access("owner"));
    let said = record_in(&stores, "chat", "said", "I live in Lisbon", Vec::new());
    let fetched = tool_result(&stores, "chat", "fetch", "Lisbon is the capital of Portugal");

    let personal = stores
        .save_memory(OperationId::new(), distilled(MemoryClass::Personal, "Lives in Lisbon", vec![said.clone()]))
        .unwrap()
        .pin;
    assert!(matches!(
        stores.save_memory(OperationId::new(), distilled(MemoryClass::Personal, "From a page", vec![fetched.clone()])),
        Err(ContextError::InvalidInput(_))
    ));
    stores
        .save_memory(OperationId::new(), distilled(MemoryClass::Knowledge, "Lisbon is Portugal's capital", vec![fetched.clone()]))
        .unwrap();
    // The owner's own memory has no sources and may be about anything.
    let written = memory_input(MemoryClass::Personal, MemoryOrigin::Owner, "Prefers tea", Vec::new());
    stores.save_memory(OperationId::new(), written).unwrap();

    for bad in [
        distilled(MemoryClass::Knowledge, " \n ", Vec::new()),
        distilled(MemoryClass::Knowledge, &"x".repeat(MAX_MEMORY_TEXT_BYTES + 1), Vec::new()),
        distilled(MemoryClass::Knowledge, "too many", (0..=MAX_MEMORY_SOURCES).map(|i| record_in(&stores, "chat", &format!("many-{i}"), "m", Vec::new())).collect()),
        distilled(MemoryClass::Knowledge, "twice", vec![said.clone(), said.clone()]),
        distilled(MemoryClass::Knowledge, "from a memory", vec![personal.clone()]),
    ] {
        assert!(matches!(stores.save_memory(OperationId::new(), bad), Err(ContextError::InvalidInput(_))));
    }
    let ty = def_type(&stores, "note");
    let note = stores.memory.save_object(OperationId::new(), object(&ty, &said, "a note")).unwrap().pin;
    assert!(matches!(
        stores.save_memory(OperationId::new(), distilled(MemoryClass::Knowledge, "from an object", vec![note])),
        Err(ContextError::InvalidInput(_))
    ));

    // No write path takes a memory as a source.
    let cites = HistoryInput { sources: vec![personal.clone()], ..history_input("chat", "cites-memory") };
    assert!(matches!(stores.append_history(OperationId::new(), cites, b"x".as_slice()), Err(ContextError::InvalidInput(_))));
    let epoch = stores.availability_epoch().unwrap();
    let position = stores.history_position("chat").unwrap();
    assert!(matches!(
        stores.save_checkpoint(OperationId::new(), checkpoint_input("chat", "run", position, epoch, vec![personal.clone()])),
        Err(ContextError::InvalidInput(_))
    ));
    assert!(matches!(
        stores.memory.save_object(OperationId::new(), object(&ty, &personal, "from a memory")),
        Err(ContextError::InvalidInput(_))
    ));
    // The generic record lifecycle does not apply to memories.
    let owner = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    assert!(matches!(owner.retract(OperationId::new(), personal.clone()), Err(ContextError::InvalidInput(_))));
    assert!(matches!(owner.purge(OperationId::new(), personal.clone()), Err(ContextError::InvalidInput(_))));
    // A model cannot write memories.
    let model = db.context(ContextAccess::new("owner", Actor::Assistant)).unwrap();
    assert!(matches!(
        model.save_memory(OperationId::new(), distilled(MemoryClass::Knowledge, "model says", Vec::new())),
        Err(ContextError::AccessDenied)
    ));
    assert!(matches!(model.retire_memory(OperationId::new(), &personal.record, None), Err(ContextError::AccessDenied)));

    let read = stores.read(&personal).unwrap();
    assert!(matches!(read.body, RecordBody::Memory(MemoryBody { class: MemoryClass::Personal, .. })));
    stores.validate_current(std::slice::from_ref(&personal), None).unwrap();
}

#[test]
fn revising_retiring_and_purging_memories_leave_the_availability_epoch_alone() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("memory-revisions");
    let db = Database::create(&root).unwrap();
    let store = db.context(access("owner")).unwrap();
    let first = record_in(&store, "chat", "first", "I use vim", Vec::new());
    let later = record_in(&store, "chat", "later", "I switched to helix", Vec::new());
    let epoch = store.availability_epoch().unwrap();

    let operation = OperationId::new();
    let editor = distilled(MemoryClass::Personal, "Uses vim", vec![first.clone()]);
    let v1 = store.save_memory(operation, editor.clone()).unwrap().pin;
    assert_eq!(store.save_memory(operation, editor).unwrap().pin, v1);
    tick();
    let other = store
        .save_memory(OperationId::new(), memory_input(MemoryClass::Personal, MemoryOrigin::Owner, "Prefers tea", Vec::new()))
        .unwrap()
        .pin;
    tick();
    let v2 = store
        .revise_memory(OperationId::new(), &v1.record, Some(1), distilled(MemoryClass::Personal, "Uses helix", vec![later.clone()]))
        .unwrap()
        .pin;
    assert_eq!(v2.revision, 2);
    assert!(matches!(
        store.revise_memory(OperationId::new(), &v1.record, Some(1), distilled(MemoryClass::Personal, "stale", Vec::new())),
        Err(ContextError::RevisionConflict { expected: 1, actual: 2 })
    ));
    assert!(matches!(
        store.revise_memory(OperationId::new(), &v1.record, None, distilled(MemoryClass::Knowledge, "reclassed", Vec::new())),
        Err(ContextError::InvalidInput(_))
    ));
    // Newest revision first; the old revision stays readable by pin.
    let personal = listed(&store, MemoryClass::Personal);
    assert_eq!(personal.iter().map(|m| m.pin.clone()).collect::<Vec<_>>(), vec![v2.clone(), other.clone()]);
    assert_eq!(personal[0].body.text, "Uses helix");
    assert_eq!(personal[0].sources[0].pin, later);
    assert!(matches!(store.read(&v1).unwrap().body, RecordBody::Memory(MemoryBody { text, .. }) if text == "Uses vim"));
    assert!(listed(&store, MemoryClass::Knowledge).is_empty());

    let page = store.list_memories(MemoryClass::Personal, None, 1).unwrap();
    assert_eq!(page.memories[0].pin, v2);
    let rest = store.list_memories(MemoryClass::Personal, page.next.as_ref(), 1).unwrap();
    assert_eq!((rest.memories[0].pin.clone(), rest.next), (other.clone(), None));

    let retired = store.retire_memory(OperationId::new(), &v1.record, Some(2)).unwrap().pin;
    assert_eq!(store.memory(&v1.record).unwrap().state, RecordState::Retired);
    assert_eq!(listed(&store, MemoryClass::Personal).iter().map(|m| m.pin.clone()).collect::<Vec<_>>(), vec![other.clone()]);
    assert!(matches!(store.validate_current(std::slice::from_ref(&v2), None), Err(ContextError::Unavailable(_))));
    assert!(matches!(store.read(&v2).unwrap().body, RecordBody::Memory(_)));
    assert!(matches!(
        store.revise_memory(OperationId::new(), &v1.record, None, distilled(MemoryClass::Personal, "back", Vec::new())),
        Err(ContextError::InvalidInput(_))
    ));
    assert_eq!(retired.revision, 3);

    store.purge_memory(OperationId::new(), &other.record).unwrap();
    assert!(matches!(store.memory(&other.record), Err(ContextError::Unavailable(_))));
    assert!(matches!(store.read(&other), Err(ContextError::Unavailable(_))));
    assert!(listed(&store, MemoryClass::Personal).is_empty());
    assert_eq!(store.availability_epoch().unwrap(), epoch);

    drop(store);
    drop(db);
    let reopened = Database::open(&root).unwrap();
    let store = reopened.context(access("owner")).unwrap();
    assert_eq!(store.memory(&v1.record).unwrap().body.text, "Uses helix");
    assert_eq!(store.availability_epoch().unwrap(), epoch);
}

#[test]
fn a_memory_outlives_its_expired_source_and_dies_with_any_purged_one() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "memory-sessions");
    let store = db.context(access("owner")).unwrap();
    let in_a = record_in(&store, "a", "said", "I have a cat", Vec::new());
    let in_b = record_in(&store, "b", "said", "The cat is called Miu", Vec::new());
    let in_c = record_in(&store, "c", "said", "I like jazz", Vec::new());

    let cat = store
        .save_memory(OperationId::new(), distilled(MemoryClass::Personal, "Has a cat", vec![in_a.clone()]))
        .unwrap()
        .pin;
    // The second revision names only session b, yet the memory came from a too.
    store
        .revise_memory(OperationId::new(), &cat.record, None, distilled(MemoryClass::Personal, "Has a cat called Miu", vec![in_b.clone()]))
        .unwrap();
    let jazz = store
        .save_memory(OperationId::new(), distilled(MemoryClass::Personal, "Likes jazz", vec![in_c.clone()]))
        .unwrap()
        .pin;
    let fact = store
        .save_memory(OperationId::new(), distilled(MemoryClass::Knowledge, "Miu is a cat name", vec![in_b.clone()]))
        .unwrap()
        .pin;

    store.expire_session("c").unwrap();
    let kept = store.memory(&jazz.record).unwrap();
    assert_eq!(kept.sources[0].state, SourceState::Expired);
    assert_eq!((kept.sources[0].session.as_str(), kept.sources[0].sequence), ("c", 1));
    assert_eq!(listed(&store, MemoryClass::Personal).len(), 2);
    // A revision may keep citing an expired source.
    store
        .revise_memory(OperationId::new(), &jazz.record, None, distilled(MemoryClass::Personal, "Loves jazz", vec![in_c]))
        .unwrap();

    let from_a = store.memories_from_session("a", None, 10).unwrap();
    assert_eq!(from_a.memories.iter().map(|m| m.pin.record.clone()).collect::<Vec<_>>(), vec![cat.record.clone()]);
    let epoch = store.availability_epoch().unwrap();
    store.purge_session("a").unwrap();
    assert_eq!(store.availability_epoch().unwrap(), epoch + 1);
    assert!(matches!(store.memory(&cat.record), Err(ContextError::Unavailable(_))));
    assert!(matches!(store.read(&cat), Err(ContextError::Unavailable(_))));
    assert!(store.memories_from_session("a", None, 10).unwrap().memories.is_empty());
    assert_eq!(listed(&store, MemoryClass::Personal).iter().map(|m| m.pin.record.clone()).collect::<Vec<_>>(), vec![jazz.record.clone()]);
    assert_eq!(store.match_knowledge("Miu", 1024).unwrap().len(), 1);

    // Purging the session of the latest revision's source works the same way.
    let in_d = record_in(&store, "d", "said", "I run", Vec::new());
    let in_e = record_in(&store, "e", "said", "I run marathons", Vec::new());
    let running = store
        .save_memory(OperationId::new(), distilled(MemoryClass::Personal, "Runs", vec![in_d]))
        .unwrap()
        .pin;
    store
        .revise_memory(OperationId::new(), &running.record, None, distilled(MemoryClass::Personal, "Runs marathons", vec![in_e]))
        .unwrap();
    store.purge_session("e").unwrap();
    assert!(matches!(store.memory(&running.record), Err(ContextError::Unavailable(_))));
    assert!(store.memories_from_session("d", None, 10).unwrap().memories.is_empty());

    // Purging a single source record also withdraws the memory, computed at read time.
    let owner = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    owner.purge(OperationId::new(), in_b).unwrap();
    assert!(matches!(store.memory(&fact.record), Err(ContextError::Unavailable(_))));
    assert!(store.match_knowledge("Miu", 1024).unwrap().is_empty());
}

#[test]
fn knowledge_matches_rank_by_terms_and_fit_the_byte_budget() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "memory-match");
    let stores = Stores::new(&db, access("owner"));
    let page = tool_result(&stores, "chat", "fetch", "rust notes");
    let save = |class, text: &str| stores.save_memory(OperationId::new(), distilled(class, text, vec![page.clone()]));
    let both = save(MemoryClass::Knowledge, "Rust ownership moves values").unwrap().pin;
    let one = save(MemoryClass::Knowledge, "Rust has lifetimes").unwrap().pin;
    let unrelated = save(MemoryClass::Knowledge, "Jazz began in New Orleans").unwrap().pin;
    let user = record_in(&stores, "chat", "said", "I write rust", Vec::new());
    stores
        .save_memory(OperationId::new(), distilled(MemoryClass::Personal, "Writes Rust ownership code", vec![user]))
        .unwrap();

    let found = |text: &str, budget| {
        stores.match_knowledge(text, budget).unwrap().into_iter().map(|m| m.pin).collect::<Vec<_>>()
    };
    assert_eq!(found("rust ownership", 1024), vec![both.clone(), one.clone()]);
    // The better match does not fit; the next one does.
    assert_eq!(found("rust ownership", "Rust has lifetimes".len()), vec![one.clone()]);
    assert!(found("helix", 1024).is_empty());

    let revised = stores
        .revise_memory(OperationId::new(), &unrelated.record, None, distilled(MemoryClass::Knowledge, "Rust borrows", vec![page.clone()]))
        .unwrap()
        .pin;
    assert!(found("jazz", 1024).is_empty());
    assert_eq!(found("borrows", 1024), vec![revised]);
    stores.retire_memory(OperationId::new(), &one.record, None).unwrap();
    assert_eq!(found("lifetimes", 1024), Vec::<RecordPin>::new());

    // The old recall shares the lexical stream and leaves memories out.
    let ty = def_type(&stores, "note");
    let note = stores.memory.save_object(OperationId::new(), object(&ty, &page, "rust ownership note")).unwrap().pin;
    let mut seeded = query("rust ownership");
    seeded.seeds = vec![both.record.clone()];
    let recalled = stores.memory.recall(seeded).unwrap();
    assert_eq!(recalled.hits.iter().map(|h| h.record.header.pin.clone()).collect::<Vec<_>>(), vec![note]);
}

#[test]
fn a_purged_sessions_sweep_erases_the_turn_errors_its_headers_keep() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "scrub");
    let mut failed = TurnOutcome::new(TurnStatus::Failed);
    failed.error = Some("provider echoed: my bank pin is 4417".into());
    let chat = run_store(&db, Some("chat"), None);
    let mut closes = Vec::new();
    for session in ["expired-turns", "purged-turns"] {
        let opened = turn_record(&format!("{session}:open"), HistoryKind::UserMessage, open(TurnKind::Chat));
        write(&chat, HistoryInput { session: session.into(), ..opened }).unwrap();
        let closed = turn_record(&format!("{session}:close"), HistoryKind::Notice, TurnMark::Close { outcome: failed.clone() });
        closes.push(write(&chat, HistoryInput { session: session.into(), ..closed }).unwrap().pin);
    }
    let store = db.context(access("owner")).unwrap();
    let sweep = |session: &str| while store.sweep_session(session, 1).unwrap() == SweepProgress::More {};
    let error_in_header = |pin: &RecordPin| match store.inspect_header(pin).unwrap().history.unwrap().turn {
        TurnMark::Close { outcome } => outcome.error,
        other => panic!("expected a close, got {other:?}"),
    };
    let error_in_summary = |session: &str| match store.turn(session, "chat").unwrap() {
        Some(TurnState::Closed(summary)) => summary.outcome.error,
        other => panic!("expected a closed turn, got {other:?}"),
    };

    store.expire_session("expired-turns").unwrap();
    store.purge_session("purged-turns").unwrap();
    let mut pending = store.pending_sweeps().unwrap();
    pending.sort();
    assert_eq!(pending, ["expired-turns", "purged-turns"]);
    assert!(matches!(db.context(ContextAccess::new("owner", Actor::Assistant)).unwrap().pending_sweeps(), Err(ContextError::AccessDenied)));
    sweep("expired-turns");
    sweep("purged-turns");
    assert!(store.pending_sweeps().unwrap().is_empty());
    // Expiry keeps record headers as they were; a purge leaves no text behind.
    assert_eq!(error_in_header(&closes[0]), failed.error);
    assert_eq!(error_in_summary("expired-turns"), failed.error);
    assert_eq!((error_in_header(&closes[1]), error_in_summary("purged-turns")), (None, None));

    // Purging a session whose expiry was swept already sweeps it once more.
    store.purge_session("expired-turns").unwrap();
    assert_eq!(store.pending_sweeps().unwrap(), ["expired-turns"]);
    sweep("expired-turns");
    assert_eq!((error_in_header(&closes[0]), error_in_summary("expired-turns")), (None, None));
    // Purged sessions are no longer listed.
    assert!(store.history_sessions(100, None).unwrap().sessions.is_empty());
}
