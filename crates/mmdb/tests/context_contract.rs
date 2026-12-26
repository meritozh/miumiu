use mmdb::context::*;
use mmdb::{Actor, Database, OperationId, RecordState, Scope};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{mpsc, Arc};
use std::time::Duration;

fn access(owner: &str) -> ContextAccess {
    ContextAccess::new(owner, Actor::System)
}

fn open_fresh(dir: &tempfile::TempDir, name: &str) -> Database {
    Database::create(dir.path().join(name)).unwrap()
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

fn source(context: &ContextStore<'_>, event: &str, text: &str) -> RecordPin {
    context
        .append_history(OperationId::new(), history_input("session-a", event), text.as_bytes())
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
fn history_sources_stay_within_their_owner_and_scope() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "context");
    let alice = db.context(ContextAccess::new("alice", Actor::User)).unwrap();
    let bob = db.context(access("bob")).unwrap();
    let raw = source(&alice, "a", "Alice's evidence");

    assert!(matches!(bob.read(&raw), Err(ContextError::AccessDenied)));
    let copied = HistoryInput { sources: vec![raw.clone()], ..history_input("bob-session", "copied") };
    assert!(matches!(
        bob.append_history(OperationId::new(), copied, b"copied".as_slice()),
        Err(ContextError::AccessDenied)
    ));

    // Private sources cannot leak into Personal records.
    let private = Scope::Session(ulid::Ulid::generate());
    let mut permitted = access("alice");
    permitted.scopes.push(private.clone());
    let all = db.context(permitted).unwrap();
    let mut priv_raw_in = history_input("private", "raw");
    priv_raw_in.scope = private.clone();
    let priv_raw = all.append_history(OperationId::new(), priv_raw_in, b"private fact".as_slice()).unwrap().pin;
    let leaked = HistoryInput { sources: vec![priv_raw.clone()], ..history_input("public", "leaked") };
    assert!(matches!(
        all.append_history(OperationId::new(), leaked, b"leaked".as_slice()),
        Err(ContextError::AccessDenied)
    ));
    let mut kept = HistoryInput { sources: vec![priv_raw], ..history_input("private", "kept") };
    kept.scope = private;
    let kept = all.append_history(OperationId::new(), kept, b"private copy".as_slice()).unwrap().pin;
    let public = db.context(access("alice")).unwrap();
    assert!(matches!(public.read(&kept), Err(ContextError::AccessDenied)));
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
    let context = db.context(access("owner")).unwrap();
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
    let context = db.context(access("owner")).unwrap();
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
fn tool_call_and_result_pairing_follows_retraction_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_fresh(&dir, "context");
    let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    let old = source(&store, "source", "old observation");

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
    // A historical copy survives the retraction of what it copied.
    store.retract(OperationId::new(), old).unwrap();
    assert!(store.read(&call.pin).is_ok());

    let current = source(&store, "newer", "new observation");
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
fn purge_and_copy_availability_plus_session_catalog_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("context");
    let op = OperationId::new();
    let note_input = |raw: &RecordPin| HistoryInput { sources: vec![raw.clone()], ..history_input("session-a", "note") };
    let (raw, note, copy_pin) = {
        let db = Database::create(&root).unwrap();
        let store = db.context(access("owner")).unwrap();
        let raw = source(&store, "raw", "sensitive observation");
        let note = store.append_history(op, note_input(&raw), b"sensitive inference".as_slice()).unwrap().pin;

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
        (raw, note, copy.pin)
    };
    let db = Database::open(&root).unwrap();
    let store = db.context(access("owner")).unwrap();
    // The committed write replays after reopen even though its source is gone.
    assert_eq!(store.append_history(op, note_input(&raw), b"sensitive inference".as_slice()).unwrap().pin, note);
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
fn store_identity_isolates_context_eras() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("context");
    let old = {
        let db = Database::create(&root).unwrap();
        source(&db.context(access("owner")).unwrap(), "old", "old source")
    };
    let other = Database::create(dir.path().join("other")).unwrap();
    assert!(matches!(other.context(access("owner")).unwrap().read(&old), Err(ContextError::AccessDenied)));

    // Setting a store aside and creating a fresh one at its path starts a new era.
    let retired = dir.path().join("context-retired");
    std::fs::rename(&root, &retired).unwrap();
    let fresh_db = Database::create(&root).unwrap();
    let fresh = fresh_db.context(access("owner")).unwrap();
    assert_eq!(fresh.history_position("session-a").unwrap(), 0);
    assert!(matches!(fresh.read(&old), Err(ContextError::AccessDenied)));
    let prev = Database::open(&retired).unwrap();
    assert_eq!(prev.context(access("owner")).unwrap().read_payload(&old, 0, 32).unwrap().bytes, b"old source");
}

#[test]
fn source_validation_reserves_the_new_root_depth_and_aggregate_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let db = open_fresh(&tmp, "context");
    let store = db.context(access("owner")).unwrap();
    let copy = |event: String, sources: Vec<RecordPin>| HistoryInput { sources, ..history_input("depth", &event) };
    let root = source(&store, "source", "evidence");
    let mut previous = root.clone();
    for i in 0..32 {
        previous = store.append_history(OperationId::new(), copy(format!("depth-{i}"), vec![previous]), b"depth".as_slice()).unwrap().pin;
    }
    assert!(store.read(&previous).is_ok());
    let failed = OperationId::new();
    assert!(matches!(
        store.append_history(failed, copy("too-deep".into(), vec![previous]), b"too deep".as_slice()),
        Err(ContextError::BudgetExceeded)
    ));
    assert!(store.operation_receipt(failed).unwrap().is_none());
    let wide = store.append_history(OperationId::new(), copy("wide".into(), vec![root; 64]), b"wide".as_slice()).unwrap().pin;
    assert!(matches!(
        store.append_history(OperationId::new(), copy("too-wide".into(), vec![wide; 64]), b"too wide".as_slice()),
        Err(ContextError::BudgetExceeded)
    ));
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
        let store = db.context(access("owner")).unwrap();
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
        let store = db.context(access("owner")).unwrap();
        let p_store = db.context(parent.clone()).unwrap();
        let c_store = db.context(child.clone()).unwrap();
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
fn retraction_keeps_historical_copies_until_purge_and_withdraws_checkpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("context");
    let db = Database::create(&path).unwrap();
    let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    let raw = source(&store, "original", "SQLite source text");
    let note = record_in(&store, "session-a", "note", "initial conclusion", vec![raw.clone()]);
    let other = source(&store, "other", "an unrelated observation");
    let checkpoint = store
        .save_checkpoint(
            OperationId::new(),
            checkpoint_input("session-a", "run", 3, store.availability_epoch().unwrap(), vec![raw.clone(), note.clone()]),
        )
        .unwrap()
        .pin;
    let derived = record_in(&store, "session-a", "derived", "note-derived detail", vec![note.clone()]);
    let rooted = record_in(&store, "session-a", "rooted", "raw-derived detail", vec![raw.clone()]);
    store.retract(OperationId::new(), note.clone()).unwrap();

    // A copy of a retracted record stays readable but is no longer current.
    assert!(store.validate_current(std::slice::from_ref(&derived), None).is_err());
    assert!(store.read(&derived).is_ok());
    // A summary may carry the retracted text, so every older checkpoint is withdrawn.
    assert!(store.validate_current(std::slice::from_ref(&checkpoint), None).is_err());
    assert!(matches!(store.read(&checkpoint), Err(ContextError::Unavailable(_))));

    // Copying a retracted record still succeeds; purging it blocks its copy, while another copy remains readable.
    let mut copies = Vec::new();
    for (i, original) in [&note, &other].into_iter().enumerate() {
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
    let store = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    for pin in [&derived, &rooted, &copies[0].0, &copies[1].0] {
        assert!(store.read(pin).is_ok());
    }
    let retracted = store.head(&note.record).unwrap().pin;
    store.purge(OperationId::new(), retracted).unwrap();
    for pin in [&note, &derived, &copies[0].0] {
        assert!(matches!(store.read(pin), Err(ContextError::Unavailable(_))));
    }
    assert_eq!(store.read_payload(&copies[1].0, 0, MAX_RECORD_BYTES).unwrap().bytes, copies[1].1);

    let mut blocked = history_input("snapshot-session", "copy-after-purge");
    blocked.kind = HistoryKind::Notice;
    blocked.sources = vec![note.clone(), other];
    blocked.expected_sequence = Some(2);
    let op = OperationId::new();
    assert!(matches!(
        store.append_history(op, blocked, copies[0].1.as_slice()),
        Err(ContextError::Unavailable(r)) if r == note.record
    ));
    assert!(store.operation_receipt(op).unwrap().is_none());

    // Purging the root source hides what was copied from it.
    assert!(store.read(&rooted).is_ok());
    store.purge(OperationId::new(), raw).unwrap();
    assert!(matches!(store.read(&rooted), Err(ContextError::Unavailable(_))));
}

#[test]
fn current_sources_guard_blocks_retraction_and_enforces_epoch_and_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::create(dir.path().join("context")).unwrap());
    let user = ContextAccess::new("owner", Actor::User);
    let context = db.context(user.clone()).unwrap();
    let pin = source(&context, "request", "source");
    let guard = context.validate_current_guard(std::slice::from_ref(&pin), None, Some(0)).unwrap();
    assert_eq!(guard.availability_epoch(), 0);

    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let other_db = db.clone();
    let other_pin = pin.clone();
    let thread = std::thread::spawn(move || {
        let context = other_db.context(user).unwrap();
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

    let other = db.context(access("another-owner")).unwrap();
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

fn in_session(session: &str, input: HistoryInput) -> HistoryInput {
    HistoryInput { session: session.into(), ..input }
}

#[test]
fn a_session_holds_one_open_turn_at_a_time_and_recovery_lists_them_across_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let db = open_fresh(&temp, "turns");
    let first = run_store(&db, Some("first"), None);
    let second = run_store(&db, Some("second"), None);
    let agent = run_store(&db, Some("agent"), Some("first"));
    let first_open = turn_record("first:user", HistoryKind::UserMessage, open(TurnKind::Chat));
    let first_operation = OperationId::new();
    let opened = first.append_history(first_operation, first_open.clone(), b"payload".as_slice()).unwrap();

    // While one run's turn is open, no other run opens one in the session,
    // not even a child of the open turn's run; the refused open leaves no turn.
    let busy = TurnViolation::SessionBusy { open_run: "first".into() };
    assert_eq!(violation(write(&second, turn_record("second:work", HistoryKind::Notice, open(TurnKind::Work)))), busy);
    assert_eq!(violation(write(&agent, turn_record("agent:user", HistoryKind::UserMessage, open(TurnKind::Agent)))), busy);
    assert!(second.turn("turns", "second").unwrap().is_none());
    // The open turn's own run still hears that it is open, before the session is busy.
    assert_eq!(violation(write(&first, turn_record("again", HistoryKind::UserMessage, open(TurnKind::Chat)))), TurnViolation::AlreadyOpen);
    // A standalone record of another run is no turn to hold, and lands.
    write(&second, turn_record("second:notice", HistoryKind::Notice, TurnMark::once(TurnKind::Notice))).unwrap();
    write(&first, turn_record("first:step", HistoryKind::Notice, TurnMark::Continue)).unwrap();
    // Other sessions open turns of their own meanwhile.
    write(&second, in_session("elsewhere", turn_record("second:elsewhere", HistoryKind::Notice, open(TurnKind::Work)))).unwrap();
    write(&agent, in_session("third", turn_record("agent:third", HistoryKind::UserMessage, open(TurnKind::Agent)))).unwrap();

    let runs = |session: &str| -> Vec<_> {
        let page = first.open_turns(Some(session), None, 10).unwrap();
        page.turns.iter().map(|t| (t.run.clone(), t.kind, t.parent_run.clone())).collect()
    };
    assert_eq!(runs("turns"), vec![("first".to_owned(), TurnKind::Chat, None)]);
    assert_eq!(runs("third"), vec![("agent".to_owned(), TurnKind::Agent, Some("first".to_owned()))]);
    let page = first.open_turns(None, None, 2).unwrap();
    let rest = first.open_turns(None, page.next.as_ref(), 2).unwrap();
    let all: Vec<_> = page.turns.iter().chain(&rest.turns).map(|t| (t.session.as_str(), t.run.as_str())).collect();
    // Keys order sessions by length-prefixed identity: "third" and "turns" precede "elsewhere".
    assert_eq!(all, vec![("third", "agent"), ("turns", "first"), ("elsewhere", "second")]);
    assert!(rest.next.is_none());
    let user = db.context(ContextAccess::new("owner", Actor::User)).unwrap();
    assert!(matches!(user.open_turns(None, None, 10), Err(ContextError::AccessDenied)));

    // Once the open turn closes, the next run opens its turn there.
    write(&first, turn_record("first:close", HistoryKind::Notice, close(TurnStatus::Interrupted))).unwrap();
    write(&second, turn_record("second:work", HistoryKind::Notice, open(TurnKind::Work))).unwrap();
    assert!(matches!(first.turn("turns", "first").unwrap(), Some(TurnState::Closed(_))));
    assert!(matches!(first.turn("turns", "second").unwrap(), Some(TurnState::Open(_))));
    assert!(first.turn("turns", "never").unwrap().is_none());
    // An exact retry of the first run's committed open replays its receipt,
    // although another run's turn is open now.
    assert_eq!(first.append_history(first_operation, first_open.clone(), b"payload".as_slice()).unwrap(), opened);
    assert_eq!(write(&first, first_open).unwrap(), opened);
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
    let stores = db.context(access("owner")).unwrap();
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
    let position = stores.history_position("chat").unwrap();
    let epoch = stores.availability_epoch().unwrap();
    let summary = stores
        .save_checkpoint(OperationId::new(), checkpoint_input("chat", "run", position, epoch, vec![said.clone()]))
        .unwrap()
        .pin;
    assert!(matches!(
        stores.save_memory(OperationId::new(), distilled(MemoryClass::Knowledge, "from a checkpoint", vec![summary])),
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
    let stores = db.context(access("owner")).unwrap();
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

    // Chinese text matches by single characters and pairs, with no spaces between words.
    let window = save(MemoryClass::Knowledge, "项目默认使用交易日窗口").unwrap().pin;
    assert_eq!(found("交易日", 1024), vec![window.clone()]);
    assert_eq!(found("什么是交易日窗口", 1024), vec![window]);
    assert!(found("锆石", 1024).is_empty());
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
