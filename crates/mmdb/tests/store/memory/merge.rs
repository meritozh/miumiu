use super::*;
use mmdb::store::memory::{MergeBasis, ProposalResult, Source, MAX_MERGED_MEMORIES};

fn basis(item: &Memory) -> MergeBasis {
    MergeBasis {
        id: item.id,
        revision: item.revision,
    }
}

fn merge(members: &[&Memory], text: &str) -> DistilledChange {
    DistilledChange::Merge {
        merges: members.iter().map(|m| basis(m)).collect(),
        text: text.into(),
        sources: vec![],
    }
}

fn propose(db: &Store, session: &SessionView, changes: Vec<DistilledChange>) -> ProposalResult {
    let (_, Applied::Proposals(result)) = db.commit_memory(&round(session, changes), 30).unwrap()
    else {
        panic!("missing proposal result")
    };
    result
}

fn item(db: &Store, id: Uuid) -> Memory {
    db.snapshot().memory(id).unwrap().unwrap()
}

fn one(db: &Store, session: &SessionView, change: DistilledChange) -> Memory {
    let result = propose(db, session, vec![change]);
    assert_eq!(result.changed.len(), 1);
    item(db, result.changed[0])
}

fn confirm(item: &Memory) -> OwnerEdit {
    OwnerEdit::Confirm {
        id: item.id,
        expected: item.revision,
        text: None,
    }
}

fn forget(item: &Memory) -> OwnerEdit {
    OwnerEdit::Forget {
        id: item.id,
        expected: Some(item.revision),
    }
}

fn revise(item: &Memory, text: &str) -> OwnerEdit {
    OwnerEdit::Revise {
        id: item.id,
        expected: Some(item.revision),
        text: text.into(),
    }
}

fn project_round(db: &Store, n: u128) -> SessionView {
    let mut spec = head(sid(n)).spec().clone();
    spec.project = Some("alpha".into());
    let head = SessionHead::freeze(spec, "frozen".into(), vec![], None).unwrap();
    db.commit(&ChangeSet::open(&head)).unwrap();
    let mut view = SessionView::new(head.record().clone());
    apply(db, &mut view, Command::Submit(input(1)));
    apply(db, &mut view, event(Event::Intent(intent())));
    apply(
        db,
        &mut view,
        event(Event::Tool {
            call: intent().call,
            attempt: 1,
            completion: Completion::Ok("tool".into()),
        }),
    );
    apply(
        db,
        &mut view,
        event(Event::Finish(Outcome::Completed, Usage::default())),
    );
    view
}

#[test]
fn merge_validates_members_and_evidence_in_the_writing_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let a = save(&db, 1, add(Personal, "a"));
    let b = one(&db, &settled(&db, 1), source(Personal, "b", vec![1]));
    let c = save(&db, 2, add(Knowledge, "c"));
    let scoped = |project: &str| OwnerEdit::Add {
        class: Personal,
        scope: Scope::Project(project.into()),
        text: "scoped".into(),
    };
    let alpha = save(&db, 3, scoped("alpha"));
    let beta = save(&db, 4, scoped("beta"));
    let session = project_round(&db, 2);
    let before = db.snapshot().cursor().unwrap();
    let stale = Memory {
        revision: 2,
        ..b.clone()
    };
    let unknown = Memory {
        id: Uuid::nil(),
        ..b.clone()
    };
    let cite = |sources| DistilledChange::Merge {
        merges: vec![basis(&a)],
        text: "bad".into(),
        sources,
    };
    for bad in [
        merge(&[], "bad"),
        merge(&[&b], "bad"),
        merge(&[&a, &a], "bad"),
        merge(&[&a; MAX_MERGED_MEMORIES + 1], "bad"),
        merge(&[&a, &c], "bad"),
        merge(&[&a, &alpha], "bad"),
        merge(&[&beta], "bad"),
        merge(&[&a, &stale], "bad"),
        merge(&[&a, &unknown], "bad"),
        merge(&[&a], "  "),
        cite(vec![3]),
        cite(vec![2]),
        cite(vec![1, 1]),
        cite(vec![1; MAX_MEMORY_SOURCES + 1]),
        cite(vec![session.state.seq + 1]),
    ] {
        let attempt = round(&session, vec![source(Personal, "rollback", vec![1]), bad]);
        assert!(matches!(
            db.commit_memory(&attempt, 2),
            Err(StoreError::Invalid(_))
        ));
    }
    let update = DistilledChange::Revise {
        id: b.id,
        expected: 1,
        text: "updated".into(),
        sources: vec![1],
    };
    let attempt = round(&session, vec![update, merge(&[&a, &stale], "same round")]);
    assert!(matches!(
        db.commit_memory(&attempt, 2),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(db.snapshot().cursor().unwrap(), before);
    assert_eq!(db.snapshot().distilled_through(sid(2)).unwrap(), 0);
    assert_eq!(item(&db, b.id), b);
    let proposal = one(&db, &session, merge(&[&alpha], "better"));
    assert_eq!(proposal.scope, alpha.scope);
    assert_eq!(proposal.class, Personal);
    assert_eq!(proposal.tier, Tier::Inferred);
    assert!(proposal.sources.is_empty());
    assert_eq!(db.snapshot().memories_from_session(sid(2)).count(), 1);
}

#[test]
fn pending_merges_protect_members_and_confirmation_is_strict() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let a = save(&db, 1, add(Personal, "green tea"));
    let b = one(&db, &settled(&db, 1), source(Personal, "tea", vec![1]));
    let c = save(&db, 2, add(Personal, "water"));
    let rejected = save(&db, 3, add(Personal, "fenced"));
    save(&db, 4, forget(&rejected));
    let result = propose(
        &db,
        &settled(&db, 2),
        vec![
            merge(&[&a, &b], "FENCED"),
            merge(&[&a, &b], " Water "),
            merge(&[&a, &b], " GREEN  TEA "),
            merge(&[&b, &c], "overlap"),
            DistilledChange::Revise {
                id: b.id,
                expected: 1,
                text: "rewrite".into(),
                sources: vec![1],
            },
            DistilledChange::Forget {
                id: b.id,
                expected: 1,
            },
        ],
    );
    assert_eq!(
        (result.changed.len(), result.fenced, result.redundant),
        (1, 1, 4)
    );
    let m = item(&db, result.changed[0]);
    assert_eq!(m.merges, [basis(&a), basis(&b)]);
    assert_eq!(
        db.snapshot().merge_basis(&m).unwrap(),
        [(a.clone(), true), (b.clone(), true)]
    );
    let nested = propose(&db, &settled(&db, 3), vec![merge(&[&m, &c], "nested")]);
    assert_eq!(nested.redundant, 1);
    assert!(matches!(
        db.commit_memory(&owner(5, revise(&m, "bypass")), 1),
        Err(StoreError::Invalid(_))
    ));
    let edited = save(&db, 5, revise(&b, "user correction"));
    assert_eq!(
        db.snapshot().merge_basis(&m).unwrap(),
        [(a.clone(), true), (edited, false)]
    );
    let before = db.snapshot().cursor().unwrap();
    assert!(matches!(
        db.commit_memory(&owner(6, confirm(&m)), 2),
        Err(StoreError::MergeOutdated)
    ));
    assert_eq!(db.snapshot().cursor().unwrap(), before);
    assert_eq!(item(&db, a.id), a);
    assert_eq!(item(&db, m.id), m);
    save(&db, 7, forget(&a));
    assert!(matches!(
        db.commit_memory(&owner(6, confirm(&m)), 2),
        Err(StoreError::MergeOutdated)
    ));
}

#[test]
fn tool_evidence_is_inherited_even_when_the_only_new_source_is_owner_input() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let a = one(
        &db,
        &project_round(&db, 1),
        source(Knowledge, "tool claim", vec![3]),
    );
    let b = save(&db, 1, add(Knowledge, "owner claim"));
    let m = one(
        &db,
        &settled(&db, 2),
        DistilledChange::Merge {
            merges: vec![basis(&a), basis(&b)],
            text: "combined".into(),
            sources: vec![1],
        },
    );
    assert_eq!(
        m.sources,
        [Source {
            session: sid(2),
            seq: 1
        }]
    );
    assert_eq!(m.tier, Tier::Inferred);
    assert_eq!(db.snapshot().model_memory(m.id, None).unwrap(), None);
    assert!(db
        .snapshot()
        .recall("combined", None, None)
        .unwrap()
        .is_empty());
    assert_eq!(
        db.snapshot().match_knowledge("combined", 100).unwrap(),
        [m.clone()]
    );
    let before = db.snapshot().cursor().unwrap();
    let confirmed = save(&db, 2, confirm(&m));
    assert_eq!(confirmed.tier, Tier::OwnerConfirmed);
    assert_eq!(
        db.snapshot().model_memory(m.id, None).unwrap(),
        Some(confirmed)
    );
    let events = db
        .snapshot()
        .events_after(before)
        .next()
        .unwrap()
        .unwrap()
        .events;
    assert_eq!(events.len(), 3);
    assert_eq!(events[0], MemoryEvent::Confirmed { fact: m.id });
    for (event, member) in events[1..].iter().zip([a, b]) {
        assert_eq!(
            *event,
            MemoryEvent::Invalidated {
                fact: member.id,
                class: member.class,
                tier: member.tier,
                scope: member.scope,
                why: Why::Superseded(m.id),
            }
        );
        assert!(item(&db, member.id).forgotten);
    }
    assert_eq!(
        db.snapshot()
            .memory_page(None, true, None, 10)
            .unwrap()
            .memories
            .len(),
        0
    );
    let result = propose(
        &db,
        &settled(&db, 3),
        vec![source(Knowledge, "owner claim", vec![1])],
    );
    assert_eq!(
        result.changed.len(),
        1,
        "supersession must not fence the statement"
    );
}

#[test]
fn project_knowledge_merges_with_tool_citations_are_hidden_but_still_deduplicated() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let add = |text: &str| OwnerEdit::Add {
        class: Knowledge,
        scope: Scope::Project("alpha".into()),
        text: text.into(),
    };
    let a = save(&db, 1, add("one"));
    let b = save(&db, 2, add("two"));
    let result = propose(
        &db,
        &project_round(&db, 1),
        vec![
            DistilledChange::Merge {
                merges: vec![basis(&a)],
                text: "combined".into(),
                sources: vec![3],
            },
            merge(&[&b], "Combined"),
        ],
    );
    assert_eq!((result.changed.len(), result.redundant), (1, 1));
    let view = db.snapshot();
    assert!(view
        .recall("combined", None, Some("alpha"))
        .unwrap()
        .is_empty());
    assert!(view
        .model_memory(result.changed[0], Some("alpha"))
        .unwrap()
        .is_none());
}

#[test]
fn purging_a_leaf_removes_the_whole_dependent_chain_and_restores_only_survivors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let session = settled(&db, 1);
    let a = one(&db, &session, source(Personal, "leaf-erase952", vec![1]));
    let b = one(
        &db,
        &settled(&db, 2),
        source(Personal, "surviving proposal", vec![1]),
    );
    let c = save(&db, 1, add(Personal, "surviving Owner"));
    let m1 = one(&db, &settled(&db, 3), merge(&[&a, &b], "first-erase952"));
    let m1 = save(&db, 2, confirm(&m1));
    let m2 = one(&db, &settled(&db, 4), merge(&[&m1, &c], "second-erase952"));
    let m2 = save(&db, 3, confirm(&m2));
    let m2 = save(&db, 4, revise(&m2, "rewrite-erase952"));
    assert_eq!(db.snapshot().memories_from_session(sid(1)).count(), 3);
    assert_eq!(db.snapshot().memories_from_session(sid(3)).count(), 2);
    let before = db.snapshot().cursor().unwrap();
    let cursor = db.purge(&[(sid(1), session.state.version)]).unwrap();
    drop(db);
    assert_no_statement(&path, b"erase952");
    let db = Store::open(&path).unwrap();
    let view = db.snapshot();
    assert!(view.recall("erase952", None, None).unwrap().is_empty());
    let batch = view.events_after(before).next().unwrap().unwrap();
    assert_eq!(batch.cursor, cursor);
    assert_eq!(batch.events.len(), 5);
    for old in [a, m1, m2] {
        assert_eq!(view.memory(old.id).unwrap(), None);
        assert!(batch.events.iter().any(|e| matches!(e, MemoryEvent::Invalidated { fact, why: Why::SourcePurged, .. } if *fact == old.id)));
    }
    for n in [1, 3, 4] {
        assert_eq!(view.memories_from_session(sid(n)).count(), 0);
    }
    assert_eq!(view.memories_from_session(sid(2)).count(), 1);
    for survivor in [&b, &c] {
        let restored = item(&db, survivor.id);
        assert_eq!(
            restored,
            Memory {
                revision: survivor.revision + 2,
                ..survivor.clone()
            }
        );
        assert!(batch.events.contains(&MemoryEvent::Restored {
            fact: survivor.id,
            revision: restored.revision
        }));
    }
    assert_eq!(view.recall("surviving", None, None).unwrap().len(), 2);
    assert_eq!(
        view.memory_page(None, true, None, 10).unwrap().memories,
        [item(&db, b.id)]
    );
}

#[test]
fn purging_the_uncited_round_restores_a_live_merge_but_never_an_owner_forgotten_one() {
    for forgotten in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Store::create(&path).unwrap();
        let a = save(&db, 1, add(Knowledge, "untouched"));
        let session = settled(&db, 1);
        let m = one(&db, &session, merge(&[&a], "erase461"));
        let m = save(&db, 2, confirm(&m));
        if forgotten {
            save(&db, 3, forget(&m));
        }
        let before = db.snapshot().cursor().unwrap();
        db.purge(&[(sid(1), session.state.version)]).unwrap();
        let events = db
            .snapshot()
            .events_after(before)
            .next()
            .unwrap()
            .unwrap()
            .events;
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e, MemoryEvent::Restored { .. })),
            !forgotten
        );
        assert_eq!(item(&db, a.id).forgotten, forgotten);
        assert_eq!(db.snapshot().memory(m.id).unwrap(), None);
        assert_eq!(
            db.snapshot()
                .match_knowledge("untouched", 100)
                .unwrap()
                .is_empty(),
            forgotten
        );
        assert!(db
            .snapshot()
            .match_knowledge("erase461", 100)
            .unwrap()
            .is_empty());
        drop(db);
        assert_no_statement(&path, b"erase461");
    }
}

fn unmerge(item: &Memory) -> OwnerEdit {
    OwnerEdit::Unmerge {
        id: item.id,
        expected: item.revision,
    }
}

#[test]
fn undo_after_owner_revision_restores_originals_and_fences_their_new_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let a = save(&db, 1, add(Personal, "one"));
    let b = one(&db, &settled(&db, 1), source(Personal, "two", vec![1]));
    let m = one(&db, &settled(&db, 2), merge(&[&a, &b], "together"));
    for target in [&a, &m] {
        assert!(matches!(
            db.commit_memory(&owner(2, unmerge(target)), 40),
            Err(StoreError::Invalid(_))
        ));
    }
    let confirmed = save(&db, 2, confirm(&m));
    let edited = save(&db, 3, revise(&confirmed, "edited replacement"));
    assert!(matches!(
        db.commit_memory(&owner(4, unmerge(&confirmed)), 60),
        Err(StoreError::MemoryConflict { current: 3 })
    ));
    let before = db.snapshot().cursor().unwrap();
    let (_, Applied::Item(retired)) = db.commit_memory(&owner(4, unmerge(&edited)), 999).unwrap()
    else {
        panic!()
    };
    assert!(retired.forgotten);
    let after = db.snapshot().cursor().unwrap();
    assert_eq!(save(&db, 4, unmerge(&edited)), retired);
    assert_eq!(db.snapshot().cursor().unwrap(), after);
    assert!(matches!(
        db.commit_memory(&owner(5, unmerge(&retired)), 999),
        Err(StoreError::Gone)
    ));
    drop(db);
    let db = Store::open(&path).unwrap();
    let view = db.snapshot();
    let batch = view.events_after(before).next().unwrap().unwrap();
    assert_eq!(batch.cursor, after);
    assert_eq!(
        batch.events,
        [
            MemoryEvent::Restored {
                fact: a.id,
                revision: 3
            },
            MemoryEvent::Restored {
                fact: b.id,
                revision: 3
            },
            MemoryEvent::Invalidated {
                fact: m.id,
                class: Personal,
                tier: Tier::OwnerStated,
                scope: Scope::Global,
                why: Why::Unmerged
            },
        ]
    );
    let a = Memory { revision: 3, ..a };
    let b = Memory { revision: 3, ..b };
    assert_eq!(item(&db, a.id), a);
    assert_eq!(item(&db, b.id), b);
    assert_eq!(
        view.memory_page(None, true, None, 10).unwrap().memories,
        [b.clone()]
    );
    assert_eq!(view.recall("one", None, None).unwrap(), [a.clone()]);
    let result = propose(
        &db,
        &settled(&db, 3),
        vec![
            merge(&[&b, &a], "paraphrased"),
            source(Personal, "edited replacement", vec![1]),
        ],
    );
    assert_eq!((result.fenced, result.changed.len()), (1, 1));
    let updated = save(&db, 5, revise(&a, "one corrected"));
    let next = one(&db, &settled(&db, 4), merge(&[&b, &updated], "paraphrased"));
    assert_eq!(next.merges, [basis(&b), basis(&updated)]);
}

#[test]
fn only_owner_rejection_fences_a_pending_member_set_across_purge_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let a = save(&db, 1, add(Personal, "one"));
    let b = save(&db, 2, add(Personal, "two"));
    let proposal = || merge(&[&a, &b], "erase749");
    one(&db, &settled(&db, 1), proposal());
    db.commit_memory(&Mutation::ClearDistilled, 50).unwrap();
    let pending = one(&db, &settled(&db, 2), proposal());
    let retract = DistilledChange::Forget {
        id: pending.id,
        expected: 1,
    };
    let result = propose(&db, &settled(&db, 3), vec![retract, proposal()]);
    assert_eq!(result.changed.len(), 2);
    save(&db, 3, forget(&item(&db, result.changed[1])));
    let sessions = (1..=3)
        .map(|n| {
            (
                sid(n),
                db.snapshot().state(sid(n)).unwrap().unwrap().version,
            )
        })
        .collect::<Vec<_>>();
    db.purge(&sessions).unwrap();
    drop(db);
    assert_no_statement(&path, b"erase749");
    let db = Store::open(&path).unwrap();
    let result = propose(
        &db,
        &settled(&db, 4),
        vec![
            merge(&[&b, &a], "new wording"),
            source(Personal, "ERASE749", vec![1]),
        ],
    );
    assert_eq!(result.fenced, 2);
    assert!(result.changed.is_empty());
    let updated = save(&db, 4, revise(&b, "two revised"));
    one(&db, &settled(&db, 5), merge(&[&a, &updated], "new wording"));
}

#[test]
fn a_forgotten_confirmed_merge_cannot_be_undone() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let a = save(&db, 1, add(Personal, "one"));
    let m = one(&db, &settled(&db, 1), merge(&[&a], "replacement"));
    let m = save(&db, 2, confirm(&m));
    let m = save(&db, 3, forget(&m));
    assert!(matches!(
        db.commit_memory(&owner(4, unmerge(&m)), 1),
        Err(StoreError::Gone)
    ));
    assert!(item(&db, a.id).forgotten);
}

#[test]
fn clearing_suggestions_prevents_purge_or_undo_from_reviving_archived_proposals() {
    for use_undo in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = Store::create(dir.path().join("db")).unwrap();
        let owner_fact = save(&db, 1, add(Personal, "owner survivor"));
        let proposal = one(&db, &settled(&db, 1), source(Personal, "cleared proposal", vec![1]));
        let round = settled(&db, 2);
        let merged = one(&db, &round, merge(&[&owner_fact, &proposal], "combined"));
        let merged = save(&db, 2, confirm(&merged));
        db.commit_memory(&Mutation::ClearDistilled, 50).unwrap();
        if use_undo {
            save(&db, 3, unmerge(&merged));
        } else {
            db.purge(&[(sid(2), round.state.version)]).unwrap();
        }
        let view = db.snapshot();
        assert!(!item(&db, owner_fact.id).forgotten);
        assert!(item(&db, proposal.id).forgotten);
        assert!(view.model_memory(proposal.id, None).unwrap().is_none());
    }
}

#[test]
fn an_outdated_pending_merge_does_not_block_updates_to_its_other_members() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let a = save(&db, 1, add(Personal, "owner one"));
    let b = one(&db, &settled(&db, 1), source(Personal, "pending two", vec![1]));
    one(&db, &settled(&db, 2), merge(&[&a, &b], "stale merge"));
    save(&db, 2, revise(&a, "owner one edited"));
    let revised = propose(
        &db,
        &settled(&db, 3),
        vec![DistilledChange::Revise {
            id: b.id,
            expected: b.revision,
            text: "pending two updated".into(),
            sources: vec![1],
        }],
    );
    assert_eq!(revised.changed, [b.id]);
    assert_eq!(revised.redundant, 0);
}
