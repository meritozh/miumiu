use miumiu_core::{
    decide::{
        decide, ChangeSet, Command, Completion, Event, Ids, Observation, ReceiptStatus, Rejection,
        SessionView, Submission, Supplied, WhenBusy,
    },
    entry::{
        Answer, Ask, Author, Entry, Execution, Intent, Outcome, Part, Resolution, ResourceClaim,
        ToolPolicy, Usage,
    },
    session::{
        AgentRef, BlobRef, CallId, GateId, Model, ReceiptId, SessionHead, SessionId, SessionKind,
        SessionSpec,
    },
    EffectClass,
};
use mmdb::{
    store::STORE_FORMAT_ID,
    store_format::{require_managed_store, StoreFormatError, StoreManifest, STORE_MANIFEST_FILE},
    CommitCursor, Store, StoreError,
};
use uuid::Uuid;

fn sid(n: u128) -> SessionId {
    SessionId(Uuid::from_u128(n))
}

#[test]
fn snapshot_keeps_the_exclusive_lease_until_its_last_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = Store::create(&root).unwrap();
    let snapshot = store.snapshot();
    let era = snapshot.era().clone();
    assert_eq!(
        require_managed_store(&root, "mmdb-v10")
            .unwrap()
            .manifest()
            .store_era_id(),
        &era
    );
    assert!(matches!(
        Store::create(&root),
        Err(StoreError::Format(StoreFormatError::Busy(_)))
    ));
    drop(store);
    assert!(matches!(
        Store::open(&root),
        Err(StoreError::Format(StoreFormatError::Busy(_)))
    ));
    assert_eq!(snapshot.cursor().unwrap(), CommitCursor(0));
    assert_eq!(snapshot.sessions().count(), 0);
    assert_eq!(snapshot.records(sid(1), u64::MAX).count(), 0);
    assert!(snapshot.session(sid(1)).unwrap().is_none());
    assert_eq!(snapshot.gates().count(), 0);
    assert_eq!(snapshot.claims().count(), 0);
    drop(snapshot);
    assert!(Store::create(&root).is_err());
    let reopened = Store::open(&root).unwrap();
    assert_eq!(reopened.snapshot().era(), &era);
    assert_eq!(reopened.snapshot().cursor().unwrap(), CommitCursor(0));
}

#[test]
fn open_rejects_legacy_incomplete_and_wrong_era_roots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    std::fs::create_dir(&root).unwrap();
    StoreManifest::new("mmdb-v9", Default::default())
        .unwrap()
        .write_new(&root)
        .unwrap();
    assert!(matches!(
        Store::open(&root),
        Err(StoreError::Format(StoreFormatError::FormatMismatch { .. }))
    ));
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    let partial = dir.path().join("partial");
    std::fs::create_dir(&partial).unwrap();
    StoreManifest::new(STORE_FORMAT_ID, Default::default())
        .unwrap()
        .write_new(&partial)
        .unwrap();
    assert!(matches!(Store::open(&partial), Err(StoreError::Corrupt(_))));
    assert_eq!(std::fs::read_dir(&partial).unwrap().count(), 1);
    let other = dir.path().join("other");
    drop(Store::create(&other).unwrap());
    std::fs::copy(
        partial.join(STORE_MANIFEST_FILE),
        other.join(STORE_MANIFEST_FILE),
    )
    .unwrap();
    assert!(matches!(Store::open(&other), Err(StoreError::Corrupt(_))));
}

fn head(id: SessionId) -> SessionHead {
    SessionHead::freeze(
        SessionSpec {
            id,
            session_root: id,
            disclose_memory: false,
            memory_visible_from: 1,
            kind: SessionKind::Chat,
            agent: AgentRef::External {
                profile: "scripted".into(),
            },
            cwd: "/project".into(),
            agents_files: Vec::new(),
            mode_ceiling: Default::default(),
            features: Default::default(),
            model: Model {
                id: "mock".into(),
                reasoning_effort: None,
            },
            project: None,
            forked_from: None,
            epoch: 1,
            visible_from: 1,
        },
        "frozen".into(),
        vec![],
        None,
    )
    .unwrap()
}

fn supplied() -> Supplied {
    Supplied {
        now_ms: 100,
        ids: Ids {
            gate: Some(GateId(Uuid::from_u128(10))),
            ..Default::default()
        },
    }
}

fn input(n: u128) -> Submission {
    Submission {
        receipt: ReceiptId(Uuid::from_u128(n)),
        author: Author::Owner,
        parts: vec![Part::Text(format!("task {n}"))],
        reply_to: None,
        self_contained: false,
        when_busy: WhenBusy::Queue,
        budget: Default::default(),
    }
}

fn event(event: Event) -> Command {
    Command::Observed(Observation { turn: 1, event })
}

fn apply(store: &Store, view: &mut SessionView, command: Command) -> CommitCursor {
    let change = decide(view, command, &supplied()).unwrap();
    let cursor = store.commit(&change).unwrap();
    view.apply(change).unwrap();
    cursor
}

fn start(store: &Store, id: SessionId) -> SessionView {
    let head = head(id);
    store.commit(&ChangeSet::open(&head)).unwrap();
    let mut view = SessionView::new(head.record().clone());
    apply(store, &mut view, Command::Submit(input(1)));
    view
}

#[test]
fn a_late_blob_failure_rolls_back_the_tree_and_cursor_then_one_snapshot_sees_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path().join("db")).unwrap();
    let parent = head(sid(1));
    let mut child_spec = head(sid(2)).spec().clone();
    child_spec.kind = SessionKind::Child {
        parent: sid(1),
        call: CallId(Uuid::from_u128(3)),
    };
    let child = SessionHead::freeze(child_spec, "frozen".into(), vec![], None).unwrap();
    let mut actor = SessionView::new(child.record().clone());
    let mut changes = vec![ChangeSet::open(&parent), ChangeSet::open(&child)];
    let media = BlobRef::of(b"normalized");
    let mut sub = input(1);
    sub.parts.push(Part::Media {
        mime: "image/png".into(),
        blob: media,
    });
    let submit = decide(&actor, Command::Submit(sub), &supplied()).unwrap();
    actor.apply(submit.clone()).unwrap();
    changes.push(submit);
    let before = store.snapshot();
    assert!(matches!(
        store.commit_tree(&changes),
        Err(StoreError::MissingBlob)
    ));
    let failed = store.snapshot();
    assert_eq!(failed.cursor().unwrap(), CommitCursor(0));
    assert_eq!(failed.sessions().count(), 0);
    assert_eq!(failed.records(sid(2), 0).count(), 0);
    assert!(failed.turn(sid(2), 1).unwrap().is_none());
    assert!(failed.receipt(sid(2), input(1).receipt).unwrap().is_none());
    assert_eq!(failed.blob_refcount(parent.record().system).unwrap(), 0);

    changes[2].blobs.insert(media, b"wrong".to_vec());
    assert!(matches!(
        store.commit_tree(&changes),
        Err(StoreError::Invalid(_))
    ));
    changes[2].blobs.insert(media, b"normalized".to_vec());
    let ask = event(Event::Gate(Ask::Question {
        text: "proceed?".into(),
    }));
    let gate = decide(&actor, ask, &supplied()).unwrap();
    actor.apply(gate.clone()).unwrap();
    changes.push(gate);
    assert_eq!(store.commit_tree(&changes).unwrap(), CommitCursor(1));
    assert_eq!(before.sessions().count(), 0);
    assert_eq!(before.cursor().unwrap(), CommitCursor(0));
    let after = store.snapshot();
    assert_eq!(after.head(sid(1)).unwrap().unwrap(), parent);
    assert_eq!(after.head(sid(2)).unwrap().unwrap(), child);
    assert_eq!(after.session(sid(2)).unwrap().unwrap(), actor);
    assert_eq!(after.blob(media).unwrap().unwrap(), b"normalized");
    assert_eq!(after.blob_refcount(parent.record().system).unwrap(), 2);
    let projection = after.gate(supplied().ids.gate.unwrap()).unwrap().unwrap();
    assert_eq!(
        (projection.root, projection.session, projection.cursor),
        (sid(1), sid(2), CommitCursor(1))
    );
    assert_eq!(after.records(sid(1), 0).count(), 0);
    assert_eq!(
        after.records(sid(2), 1).next().unwrap().unwrap(),
        actor.window[1]
    );
    assert_eq!(after.records(sid(2), 2).count(), 0);
}

#[test]
fn racing_gate_answers_publish_only_the_winning_revision() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path().join("db")).unwrap();
    let mut view = start(&store, sid(1));
    apply(&store, &mut view, event(Event::Draft("partial".into())));
    apply(
        &store,
        &mut view,
        event(Event::Gate(Ask::Question {
            text: "which?".into(),
        })),
    );
    let before = store.snapshot();
    let gate = supplied().ids.gate.unwrap();
    let answers = ["left", "right"].map(|s| {
        decide(
            &view,
            Command::Answer(gate, 1, Answer::Text(s.into())),
            &supplied(),
        )
        .unwrap()
    });
    let results = std::thread::scope(|s| {
        let a = s.spawn(|| store.commit(&answers[0]));
        let b = s.spawn(|| store.commit(&answers[1]));
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(StoreError::Stale)))
            .count(),
        1
    );
    let winner = results.iter().position(Result::is_ok).unwrap();
    assert_eq!(before.session(sid(1)).unwrap(), Some(view.clone()));
    assert_eq!(before.turn(sid(1), 1).unwrap().unwrap().draft, "partial");
    view.apply(answers[winner].clone()).unwrap();
    let after = store.snapshot();
    assert_eq!(after.cursor().unwrap().0, before.cursor().unwrap().0 + 1);
    assert_eq!(after.gate(gate).unwrap().unwrap().gate.revision, 2);
    assert_eq!(after.session(sid(1)).unwrap().unwrap(), view);
}

#[test]
fn receipt_replay_and_digest_conflict_do_not_advance_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path().join("db")).unwrap();
    let mut view = start(&store, sid(1));
    let receipt = input(1).receipt;
    let replay = decide(&view, Command::Submit(input(1)), &supplied()).unwrap();
    assert_eq!(replay.replay.unwrap().status, ReceiptStatus::Accepted(1));
    assert!(store.commit(&replay).is_err());
    let mut other = input(1);
    other.parts = vec![Part::Text("different".into())];
    assert_eq!(
        decide(&view, Command::Submit(other.clone()), &supplied()),
        Err(Rejection::Conflict)
    );
    // A caller with an incomplete receipt cache still cannot rebind the key.
    view.receipts.clear();
    let conflicting = decide(&view, Command::Submit(other), &supplied()).unwrap();
    assert!(matches!(
        store.commit(&conflicting),
        Err(StoreError::ReceiptConflict)
    ));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.receipt(sid(1), receipt).unwrap(), replay.replay);
    assert_eq!(snapshot.records(sid(1), 0).count(), 1);
    assert_eq!(snapshot.cursor().unwrap(), CommitCursor(2));
}

fn intent() -> Intent {
    Intent {
        call: CallId(Uuid::from_u128(12)),
        attempt: 1,
        effect: EffectClass::NonIdempotentWrite,
        key: None,
        claim: Some(ResourceClaim::Workspace("/project".into())),
        policy: ToolPolicy {
            execution: Execution::Shell,
            tool: "shell".into(),
            args_digest: [1; 32],
            target: "/project".into(),
            revision: "1".into(),
            boundary: [2; 32],
            permitted: true,
            receiver_guarantee: None,
        },
    }
}

#[test]
fn a_durable_confirmation_holds_the_claim_across_process_exit_until_resolution() {
    const PROBE: &str = "MMDB_V8_COMMIT_PROBE";
    if let Some(root) = std::env::var_os(PROBE) {
        let store = Store::create(root).unwrap();
        let mut view = start(&store, sid(1));
        apply(&store, &mut view, event(Event::Intent(intent())));
        apply(
            &store,
            &mut view,
            event(Event::Tool {
                call: intent().call,
                attempt: 1,
                completion: Completion::EffectUnknown,
            }),
        );
        apply(
            &store,
            &mut view,
            event(Event::Finish(Outcome::Interrupted, Usage::default())),
        );
        // Exit with no drop, close or additional persist after the acknowledgement.
        std::process::exit(0);
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("db");
    let exit = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_durable_confirmation_holds_the_claim_across_process_exit_until_resolution",
        ])
        .env(PROBE, &root)
        .status()
        .unwrap();
    assert!(exit.success());
    let store = Store::open(&root).unwrap();
    let snapshot = store.snapshot();
    assert_eq!(snapshot.cursor().unwrap(), CommitCursor(5));
    let mut actor = snapshot.session(sid(1)).unwrap().unwrap();
    assert!(actor.active().is_none());
    let entries: Vec<_> = actor.window.iter().map(|r| &r.entry).collect();
    assert!(matches!(
        entries.as_slice(),
        [
            Entry::Input { .. },
            Entry::Intent(_),
            Entry::Outcome { .. },
            Entry::Gate {
                ask: Ask::ConfirmEffect { .. },
                ..
            },
            Entry::TurnEnd {
                outcome: Outcome::Interrupted,
                ..
            }
        ]
    ));
    assert_eq!(
        actor.receipts[&input(1).receipt].status,
        ReceiptStatus::Accepted(1)
    );
    let gate = supplied().ids.gate.unwrap();
    assert_eq!(
        snapshot.gate(gate).unwrap().unwrap().cursor,
        CommitCursor(4)
    );
    let held = snapshot.claims().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].resource, intent().claim.unwrap());
    let mut second = start(&store, sid(2));
    let acquire = decide(&second, event(Event::Intent(intent())), &supplied()).unwrap();
    assert!(matches!(
        store.commit(&acquire),
        Err(StoreError::ClaimConflict)
    ));
    apply(
        &store,
        &mut actor,
        Command::Resolve(gate, "inspected".into(), Resolution::Absent),
    );
    assert_eq!(store.snapshot().claims().count(), 0);
    apply(&store, &mut second, event(Event::Intent(intent())));
    assert_eq!(
        store.snapshot().claims().next().unwrap().unwrap().session,
        sid(2)
    );
    assert_eq!(snapshot.claims().next().unwrap().unwrap().session, sid(1));
}

#[test]
fn purge_retires_ids_and_receipts_but_keeps_another_sessions_identical_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("db");
    let store = Store::create(&root).unwrap();
    let output = "large result".repeat(512);
    let key = BlobRef::of(output.as_bytes());
    let mut targets = vec![];
    for id in [sid(1), sid(2)] {
        let mut actor = start(&store, id);
        apply(&store, &mut actor, event(Event::Intent(intent())));
        apply(
            &store,
            &mut actor,
            event(Event::Tool {
                call: intent().call,
                attempt: 1,
                completion: Completion::Ok(output.clone()),
            }),
        );
        if id == sid(1) {
            apply(
                &store,
                &mut actor,
                event(Event::Gate(Ask::Question {
                    text: "ready?".into(),
                })),
            );
            apply(
                &store,
                &mut actor,
                Command::Answer(supplied().ids.gate.unwrap(), 1, Answer::Text("yes".into())),
            );
        }
        apply(
            &store,
            &mut actor,
            event(Event::Finish(Outcome::Completed, Usage::default())),
        );
        targets.push((id, actor.state.version));
    }
    let before = store.snapshot();
    assert_eq!(before.blob_refcount(key).unwrap(), 2);
    assert_eq!(before.claims().count(), 0);
    assert!(matches!(
        store.purge(&[targets[0], (sid(2), 0)]),
        Err(StoreError::Stale)
    ));
    assert_eq!(store.snapshot().cursor().unwrap(), before.cursor().unwrap());
    assert_eq!(store.snapshot().blob_refcount(key).unwrap(), 2);
    assert_eq!(store.snapshot().sessions().count(), 2);
    let cursor = store.purge(&targets[..1]).unwrap();
    assert_eq!(cursor.0, before.cursor().unwrap().0 + 1);
    assert_eq!(before.gates().count(), 1);
    assert_eq!(before.blob_refcount(key).unwrap(), 2);
    drop(before);
    drop(store);

    let store = Store::open(&root).unwrap();
    let after = store.snapshot();
    assert_eq!(after.cursor().unwrap(), cursor);
    assert_eq!(
        after.sessions().collect::<Result<Vec<_>, _>>().unwrap(),
        vec![head(sid(2)).record().clone()]
    );
    assert!(after.session(sid(1)).unwrap().is_none());
    assert!(after.head(sid(1)).unwrap().is_none());
    assert!(after.turn(sid(1), 1).unwrap().is_none());
    assert_eq!(after.records(sid(1), 0).count(), 0);
    assert_eq!(after.gates().count(), 0);
    assert_eq!(after.blob_refcount(key).unwrap(), 1);
    assert_eq!(after.blob(key).unwrap().unwrap(), output.as_bytes());
    let tombstone = after.receipt(sid(1), input(1).receipt).unwrap().unwrap();
    assert_eq!(tombstone.status, ReceiptStatus::Tombstone);
    assert_eq!(tombstone.digest, [0; 32]);
    assert!(matches!(
        store.commit(&ChangeSet::open(&head(sid(1)))),
        Err(StoreError::Gone)
    ));
    assert_eq!(
        after
            .receipt(sid(2), input(1).receipt)
            .unwrap()
            .unwrap()
            .status,
        ReceiptStatus::Accepted(1)
    );
    store.purge(&targets[1..]).unwrap();
    assert_eq!(store.snapshot().blob_refcount(key).unwrap(), 0);
    assert_eq!(
        store
            .snapshot()
            .blob_refcount(head(sid(1)).record().system)
            .unwrap(),
        0
    );
    assert!(store.snapshot().blob(key).unwrap().is_none());
}

#[test]
fn queued_media_tracks_each_reference_through_withdraw_consume_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path().join("db")).unwrap();
    let id = sid(1);
    let mut actor = start(&store, id);
    let key = BlobRef::of(b"image");
    for n in [2, 3] {
        let mut queued = input(n);
        let media = Part::Media {
            mime: "image/png".into(),
            blob: key,
        };
        queued.parts.extend([media.clone(), media]);
        let mut change = decide(&actor, Command::Submit(queued), &supplied()).unwrap();
        if n == 2 {
            change.blobs.insert(key, b"image".to_vec());
        }
        store.commit(&change).unwrap();
        actor.apply(change).unwrap();
    }
    assert_eq!(store.snapshot().blob_refcount(key).unwrap(), 4);
    assert!(store.purge(&[(id, actor.state.version)]).is_err());
    apply(&store, &mut actor, Command::Withdraw(input(2).receipt));
    assert_eq!(store.snapshot().blob_refcount(key).unwrap(), 2);
    apply(
        &store,
        &mut actor,
        event(Event::Finish(Outcome::Completed, Usage::default())),
    );
    apply(&store, &mut actor, Command::Consume);
    assert_eq!(store.snapshot().blob_refcount(key).unwrap(), 2);
    assert_eq!(store.snapshot().session(id).unwrap().unwrap(), actor);
    apply(
        &store,
        &mut actor,
        Command::Observed(Observation {
            turn: 2,
            event: Event::Finish(Outcome::Completed, Usage::default()),
        }),
    );
    store.purge(&[(id, actor.state.version)]).unwrap();
    let view = store.snapshot();
    assert_eq!(view.blob_refcount(key).unwrap(), 0);
    for n in 1..=3 {
        assert_eq!(
            view.receipt(id, input(n).receipt).unwrap().unwrap().status,
            ReceiptStatus::Tombstone
        );
    }
}

#[test]
fn an_unresolved_write_prevents_purge_even_after_turn_end() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path().join("db")).unwrap();
    let mut actor = start(&store, sid(1));
    apply(&store, &mut actor, event(Event::Intent(intent())));
    apply(
        &store,
        &mut actor,
        event(Event::Tool {
            call: intent().call,
            attempt: 1,
            completion: Completion::EffectUnknown,
        }),
    );
    let cursor = apply(
        &store,
        &mut actor,
        event(Event::Finish(Outcome::Interrupted, Usage::default())),
    );
    assert!(store.purge(&[(sid(1), actor.state.version)]).is_err());
    let snapshot = store.snapshot();
    assert_eq!(snapshot.cursor().unwrap(), cursor);
    assert_eq!(snapshot.session(sid(1)).unwrap(), Some(actor));
    assert_eq!(snapshot.claims().count(), 1);
}

#[test]
fn project_and_ui_revisions_are_independent_and_never_repeat_after_delete() {
    use mmdb::store::SettingKey;
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("db");
    let store = Store::create(&root).unwrap();
    let project = SettingKey::Project("a");
    let ui = SettingKey::Ui("a");
    let first = json!({"title": "A"});
    assert_eq!(
        store.commit_setting(project, 0, Some(&first)).unwrap(),
        (CommitCursor(1), 1)
    );
    assert_eq!(
        store.commit_setting(ui, 0, Some(&json!(null))).unwrap(),
        (CommitCursor(2), 1)
    );
    let before = store.snapshot();
    assert_eq!(
        store.commit_setting(project, 1, None).unwrap(),
        (CommitCursor(3), 2)
    );
    assert_eq!(before.setting(project).unwrap().unwrap().value, first);
    drop(before);
    drop(store);

    let store = Store::open(&root).unwrap();
    assert!(store.snapshot().setting(project).unwrap().is_none());
    assert_eq!(
        store.snapshot().setting(ui).unwrap().unwrap().value,
        json!(null)
    );
    let new = json!({"title": "B"});
    assert_eq!(
        store.commit_setting(project, 0, Some(&new)).unwrap(),
        (CommitCursor(4), 3)
    );
    assert!(matches!(
        store.commit_setting(project, 1, Some(&first)),
        Err(StoreError::SettingConflict { current: 3 })
    ));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.cursor().unwrap(), CommitCursor(4));
    let row = snapshot.setting(project).unwrap().unwrap();
    assert_eq!((row.revision, row.value), (3, new));
}

#[test]
fn staged_claims_use_stable_order_and_reject_unknown_or_overlapping_ranges_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path().join("db")).unwrap();
    let first = start(&store, sid(1));
    let second = start(&store, sid(2));
    let before = store.snapshot().cursor().unwrap();
    let reserve = |view: &SessionView, claim| {
        let mut action = intent();
        action.claim = Some(claim);
        decide(view, event(Event::Intent(action)), &supplied()).unwrap()
    };
    let mut batch = reserve(&first, ResourceClaim::Workspace("/project".into()));
    let resources = &mut batch.turn.as_mut().unwrap().claims;
    resources.insert(ResourceClaim::External("b".into()));
    resources.insert(ResourceClaim::External("a".into()));
    assert_eq!(
        resources.iter().cloned().collect::<Vec<_>>(),
        [
            ResourceClaim::Workspace("/project".into()),
            ResourceClaim::External("a".into()),
            ResourceClaim::External("b".into())
        ]
    );
    for conflict in [
        ResourceClaim::Unknown,
        ResourceClaim::Workspace("/project/nested".into()),
        ResourceClaim::Workspace("/".into()),
        ResourceClaim::External("a".into()),
    ] {
        assert!(matches!(
            store.commit_tree(&[batch.clone(), reserve(&second, conflict)]),
            Err(StoreError::ClaimConflict)
        ));
        assert_eq!(store.snapshot().cursor().unwrap(), before);
        assert_eq!(store.snapshot().claims().count(), 0);
    }
    store
        .commit_tree(&[
            batch,
            reserve(&second, ResourceClaim::Workspace("/projects".into())),
        ])
        .unwrap();
    assert_eq!(store.snapshot().claims().count(), 4);
}

#[path = "store/memory.rs"]
mod memory;
#[path = "store/search.rs"]
mod search;
