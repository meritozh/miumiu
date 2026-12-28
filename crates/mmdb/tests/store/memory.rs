use super::*;
use miumiu_core::alignment::{
    FactClass::{self, Knowledge, Personal},
    MemoryEvent, Scope, Tier, Why,
};
use mmdb::store::memory::{
    Applied, Distillation, DistilledChange, Memory, Mutation, OwnerEdit, MAX_MEMORY_SOURCES,
    MAX_MEMORY_TEXT_BYTES,
};

fn owner(operation: u128, edit: OwnerEdit) -> Mutation {
    Mutation::Owner {
        operation: Uuid::from_u128(operation),
        edit,
    }
}

fn save(db: &Store, op: u128, edit: OwnerEdit) -> Memory {
    let (_, Applied::Item(item)) = db.commit_memory(&owner(op, edit), 100).unwrap() else {
        panic!()
    };
    item
}

fn add(class: FactClass, text: &str) -> OwnerEdit {
    OwnerEdit::Add {
        class,
        scope: Scope::Global,
        text: text.into(),
    }
}

fn round(view: &SessionView, changes: Vec<DistilledChange>) -> Mutation {
    Mutation::Distill(Distillation {
        session: view.head.spec.id,
        from: 0,
        through: view.state.seq,
        changes,
    })
}

fn source(class: FactClass, text: &str, sources: Vec<u64>) -> DistilledChange {
    DistilledChange::Add {
        class,
        text: text.into(),
        sources,
    }
}

#[test]
fn owner_edits_replay_check_revisions_and_page_the_latest_active_facts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("db");
    let db = Store::create(&root).unwrap();
    for bad in [" ", &"x".repeat(MAX_MEMORY_TEXT_BYTES + 1)] {
        assert!(matches!(
            db.commit_memory(&owner(1, add(Personal, bad)), 1),
            Err(StoreError::Invalid(_))
        ));
    }
    let first = save(&db, 1, add(Personal, "tea"));
    assert_eq!(first, save(&db, 1, add(Personal, "tea")));
    assert!(matches!(
        db.commit_memory(&owner(1, add(Personal, "coffee")), 100),
        Err(StoreError::ReceiptConflict)
    ));
    assert_eq!(db.snapshot().cursor().unwrap(), CommitCursor(1));
    let other = save(&db, 2, add(Personal, "London"));
    let revise = OwnerEdit::Revise {
        id: first.id,
        expected: Some(1),
        text: "coffee".into(),
    };
    let changed = save(&db, 3, revise.clone());
    assert_eq!(changed.revision, 2);
    assert!(matches!(
        db.commit_memory(&owner(4, revise), 100),
        Err(StoreError::MemoryConflict { current: 2 })
    ));
    let snapshot = db.snapshot();
    let page = snapshot.memories(Some(Personal), None, 1).unwrap();
    assert_eq!(page.memories, [changed]);
    assert!(snapshot.memories(Some(Knowledge), page.next, 1).is_err());
    let tail = snapshot.memories(Some(Personal), page.next, 1).unwrap();
    assert!(tail.next.is_none());
    assert_eq!(tail.memories, [other]);
    let forgotten = save(
        &db,
        4,
        OwnerEdit::Forget {
            id: first.id,
            expected: Some(2),
        },
    );
    assert!(forgotten.forgotten);
    assert_eq!(forgotten.revision, 3);
    assert_eq!(snapshot.memories(None, None, 10).unwrap().memories.len(), 2);
    drop(snapshot);
    drop(db);
    let db = Store::open(&root).unwrap();
    let view = db.snapshot();
    assert_eq!(view.memory(first.id).unwrap(), Some(forgotten));
    assert_eq!(
        view.memories(None, None, 10).unwrap().memories,
        tail.memories
    );
    assert_eq!(view.visibility_epoch().unwrap(), CommitCursor(0));
    assert_eq!(view.change_hints().unwrap().memory, CommitCursor(4));
    let tail = view
        .events_after(CommitCursor(2))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0].cursor, CommitCursor(3));
    assert_eq!(
        tail[0].events,
        [MemoryEvent::Revised {
            fact: first.id,
            revision: 2
        }]
    );
    assert_eq!(
        tail[1].events,
        [MemoryEvent::Invalidated {
            fact: first.id,
            why: Why::OwnerForgot
        }]
    );
}

#[test]
fn lexical_matches_are_scoped_ranked_and_updated_with_the_fact() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    save(&db, 1, add(Personal, "Rust ownership"));
    let exact = save(&db, 2, add(Knowledge, "Rust ownership"));
    let both = save(&db, 3, add(Knowledge, "Rust ownership moves values"));
    let one = save(&db, 4, add(Knowledge, "Rust code"));
    let chinese = save(&db, 5, add(Knowledge, "项目默认使用交易日窗口"));
    let found = |q: &str, n| {
        db.snapshot()
            .match_knowledge(q, n)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(found("rust   OWNERSHIP", 1024), [exact.id, both.id, one.id]);
    assert_eq!(found("rust ownership", "Rust code".len()), [one.id]);
    assert_eq!(found("什么是交易日窗口", 1024), [chinese.id]);
    assert!(found("锆石", 1024).is_empty());
    save(
        &db,
        6,
        OwnerEdit::Revise {
            id: chinese.id,
            expected: Some(1),
            text: "calendar".into(),
        },
    );
    assert!(found("交易日", 1024).is_empty());
    assert_eq!(found("calendar", 1024), [chinese.id]);
    save(
        &db,
        7,
        OwnerEdit::Forget {
            id: chinese.id,
            expected: None,
        },
    );
    assert!(found("calendar", 1024).is_empty());
    assert!(db.snapshot().match_knowledge("", 32).is_err());
    assert!(db.snapshot().match_knowledge("x", 0).is_err());
}

#[test]
fn only_settled_history_can_source_a_round_and_a_bad_change_rolls_back_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let mut chat = start(&db, sid(1));
    let user = source(Personal, "likes tea", vec![1]);
    assert!(matches!(
        db.commit_memory(&round(&chat, vec![user.clone()]), 1),
        Err(StoreError::Stale)
    ));
    apply(&db, &mut chat, event(Event::Intent(intent())));
    apply(
        &db,
        &mut chat,
        event(Event::Tool {
            call: intent().call,
            attempt: 1,
            completion: Completion::Ok("a page".into()),
        }),
    );
    apply(
        &db,
        &mut chat,
        event(Event::Finish(Outcome::Completed, Usage::default())),
    );
    let owner = save(&db, 1, add(Personal, "mine"));
    let before = db.snapshot().cursor().unwrap();
    for bad in [
        source(Personal, "from tool", vec![3]),
        source(Knowledge, "from intent", vec![2]),
        source(Knowledge, "from turn end", vec![4]),
        source(Personal, "duplicate", vec![1, 1]),
        source(Personal, "out of window", vec![100]),
        source(Personal, "missing", vec![]),
        source(FactClass::Project, "missing project", vec![1]),
        source(Personal, "many", vec![1; MAX_MEMORY_SOURCES + 1]),
        DistilledChange::Forget {
            id: owner.id,
            expected: 1,
        },
    ] {
        let change = round(&chat, vec![source(Knowledge, "rollback", vec![3]), bad]);
        assert!(matches!(
            db.commit_memory(&change, 2),
            Err(StoreError::Invalid(_))
        ));
        let db = db.snapshot();
        assert_eq!(db.cursor().unwrap(), before);
        assert_eq!(db.events_after(before).count(), 0);
        assert_eq!(db.distilled_through(sid(1)).unwrap(), 0);
        assert!(db.match_knowledge("rollback", 100).unwrap().is_empty());
        assert_eq!(db.memories_from_session(sid(1)).count(), 0);
    }
    let changes = round(&chat, vec![user, source(Knowledge, "page", vec![3, 1])]);
    db.commit_memory(&changes, 3).unwrap();
    assert_eq!(
        db.snapshot().distilled_through(sid(1)).unwrap(),
        chat.state.seq
    );
    assert!(matches!(
        db.commit_memory(&changes, 4),
        Err(StoreError::Stale)
    ));
    let batch = db.snapshot().events_after(before).next().unwrap().unwrap();
    assert_eq!(batch.cursor, db.snapshot().change_hints().unwrap().memory);
    assert!(matches!(
        batch.events.as_slice(),
        [
            MemoryEvent::Asserted {
                tier: Tier::Observed,
                class: Personal,
                scope: Scope::Global,
                ..
            },
            MemoryEvent::Asserted {
                tier: Tier::Inferred,
                class: Knowledge,
                scope: Scope::Global,
                ..
            }
        ]
    ));
    for event in &batch.events {
        let current = db.snapshot().memory(event.fact()).unwrap().unwrap();
        assert_eq!(
            current.tier,
            if current.class == Personal {
                Tier::Observed
            } else {
                Tier::Inferred
            }
        );
    }
    let (_, Applied::Count(2)) = db.commit_memory(&Mutation::ClearDistilled, 5).unwrap() else {
        panic!()
    };
    assert_eq!(
        db.snapshot().memories(None, None, 10).unwrap().memories,
        [owner]
    );
    assert!(db
        .snapshot()
        .match_knowledge("page", 100)
        .unwrap()
        .is_empty());
}

#[test]
fn purging_any_source_withdraws_revised_and_owner_edited_facts_and_postings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let finish = |id| {
        let mut view = start(&db, id);
        apply(
            &db,
            &mut view,
            event(Event::Finish(Outcome::Completed, Usage::default())),
        );
        view
    };
    let a = finish(sid(1));
    let b = finish(sid(2));
    let old = round(&a, vec![source(Knowledge, "old-statement-547", vec![1])]);
    db.commit_memory(&old, 1).unwrap();
    let id = db.snapshot().match_knowledge("old", 100).unwrap()[0].id;
    db.commit_memory(
        &round(
            &b,
            vec![
                DistilledChange::Revise {
                    id,
                    expected: 1,
                    text: "revised-statement-547".into(),
                    sources: vec![1],
                },
                source(Knowledge, "independent", vec![1]),
            ],
        ),
        2,
    )
    .unwrap();
    assert!(db
        .snapshot()
        .match_knowledge("old", 100)
        .unwrap()
        .is_empty());
    let edit = OwnerEdit::Revise {
        id,
        expected: Some(2),
        text: "edited-statement-547".into(),
    };
    let item = save(&db, 3, edit.clone());
    assert!(item.sources.is_empty());
    assert_eq!(item.tier, Tier::OwnerStated);
    let before = db.snapshot();
    let after = before.cursor().unwrap();
    let cursor = db.purge(&[(sid(1), a.state.version)]).unwrap();
    assert_eq!(before.events_after(after).count(), 0);
    assert_eq!(before.match_knowledge("edited", 100).unwrap(), [item]);
    drop(before);
    drop(db);
    let db = Store::open(&path).unwrap();
    let view = db.snapshot();
    assert_eq!(view.memory(id).unwrap(), None);
    let purge = view.events_after(after).next().unwrap().unwrap();
    assert_eq!(purge.cursor, cursor);
    assert_eq!(
        purge.events,
        [MemoryEvent::Invalidated {
            fact: id,
            why: Why::SourcePurged
        }]
    );
    assert_eq!(view.events_after(cursor).count(), 0);
    assert_eq!(view.events_after(CommitCursor(0)).count(), 4);
    assert_eq!(view.memories_from_session(sid(1)).count(), 0);
    assert_eq!(view.memories_from_session(sid(2)).count(), 1);
    assert_eq!(view.distilled_through(sid(1)).unwrap(), 0);
    assert!(view.match_knowledge("edited", 100).unwrap().is_empty());
    assert_eq!(view.match_knowledge("independent", 100).unwrap().len(), 1);
    assert_eq!(view.visibility_epoch().unwrap(), cursor);
    assert_eq!(view.change_hints().unwrap().memory, cursor);
    assert!(matches!(db.commit_memory(&old, 6), Err(StoreError::Gone)));
    assert!(matches!(
        db.commit_memory(&owner(3, edit), 6),
        Err(StoreError::Gone)
    ));
    drop(view);
    drop(db);
    assert_no_statement(&path, b"statement-547");
}

// Inspect every live key and value, including receipts and the append-only
// journal. A stale payload could otherwise hide behind a missing index.
fn assert_no_statement(path: &std::path::Path, marker: &[u8]) {
    use fjall::{KeyspaceCreateOptions, Readable, SingleWriterTxDatabase};
    let engine = SingleWriterTxDatabase::builder(path).open().unwrap();
    let snapshot = engine.read_tx();
    assert!(engine.keyspace_exists("memory_events"));
    for name in engine.list_keyspace_names() {
        let space = engine
            .keyspace(&name, KeyspaceCreateOptions::default)
            .unwrap();
        for row in snapshot.iter(&space) {
            let (key, value) = row.into_inner().unwrap();
            for bytes in [key.as_ref(), value.as_ref()] {
                assert!(
                    !bytes.windows(marker.len()).any(|w| w == marker),
                    "statement in {name}"
                );
            }
        }
    }
}

#[test]
fn expiration_retires_originals_but_preserves_source_identity_until_purge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let id = sid(1);
    let mut view = start(&db, id);
    assert!(db.expire(&[(id, view.state.version)], 1).is_err());
    apply(
        &db,
        &mut view,
        event(Event::Finish(Outcome::Completed, Usage::default())),
    );
    db.commit_title(id, Some("label")).unwrap();
    let change = round(&view, vec![source(Knowledge, "survives", vec![1])]);
    db.commit_memory(&change, 1).unwrap();
    let before = db.snapshot();
    let before_expiry = before.cursor().unwrap();
    let at = db.expire(&[(id, view.state.version)], 123).unwrap();
    assert_eq!(before.records(id, 0).count(), 2);
    assert!(before.head(id).unwrap().is_some());
    drop(before);
    drop(db);
    let db = Store::open(&path).unwrap();
    let now = db.snapshot();
    assert_eq!(now.expired_at(id).unwrap(), Some(123));
    assert_eq!(now.title(id).unwrap().as_deref(), Some("label"));
    assert_eq!(now.records(id, 0).count(), 0);
    assert!(now.turn(id, 1).unwrap().is_none());
    assert!(now.head(id).unwrap().is_none());
    assert!(now.session(id).unwrap().is_none());
    assert_eq!(now.blob_refcount(view.head.system).unwrap(), 0);
    assert_eq!(now.change_hints().unwrap().memory, at);
    assert_eq!(now.events_after(before_expiry).count(), 0);
    let item = now.match_knowledge("survives", 100).unwrap().remove(0);
    assert_eq!(item.sources[0].session, id);
    assert!(matches!(
        db.commit_memory(&change, 2),
        Err(StoreError::Gone)
    ));
    assert!(matches!(
        db.commit(&ChangeSet::open(&head(id))),
        Err(StoreError::Gone)
    ));
    let version = now.state(id).unwrap().unwrap().version;
    assert!(matches!(
        db.purge(&[(id, view.state.version)]),
        Err(StoreError::Stale)
    ));
    db.purge(&[(id, version)]).unwrap();
    assert!(db.snapshot().memory(item.id).unwrap().is_none());
    assert!(db.snapshot().head_record(id).unwrap().is_none());
    assert!(db.snapshot().title(id).unwrap().is_none());
    assert_eq!(db.snapshot().distilled_through(id).unwrap(), 0);
}
