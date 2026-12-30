use super::*;
use crate::kernel::memory::{Distillation, DistilledChange};
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::alignment::{
    FactClass::{Knowledge, Personal},
    MemoryEvent, Scope, Tier, Why,
};
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn concurrent_memory_updates_share_the_commit_line_and_resume_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        drivers(dir.path(), MockModel::default()),
    )
    .unwrap();
    let start = kernel.inbox(None).next().await.unwrap();
    let op = Uuid::now_v7();
    let new = kernel
        .remember(op, Personal, Scope::Global, "tea".into())
        .await
        .unwrap();
    assert_eq!(
        new,
        kernel
            .remember(op, Personal, Scope::Global, "tea".into())
            .await
            .unwrap()
    );
    assert!(matches!(
        kernel
            .remember(op, Personal, Scope::Global, "changed".into())
            .await,
        Err(Error::Rejected(Rejection::Conflict))
    ));
    assert!(matches!(
        kernel
            .remember(Uuid::now_v7(), Knowledge, Scope::Global, " ".into())
            .await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    assert!(matches!(
        kernel.memories(None, None, 101).await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let (a, b) = tokio::join!(
        kernel.revise(Uuid::now_v7(), new.id, Some(1), "coffee".into()),
        kernel.revise(Uuid::now_v7(), new.id, Some(1), "water".into()),
    );
    assert!(matches!(
        (a, b),
        (Ok(_), Err(Error::MemoryConflict { current: 2 }))
            | (Err(Error::MemoryConflict { current: 2 }), Ok(_))
    ));
    let (session, fact) = tokio::join!(
        kernel.open(chat(dir.path())),
        kernel.remember(Uuid::now_v7(), Knowledge, Scope::Global, "日历".into())
    );
    session.unwrap();
    let fact = fact.unwrap();
    let kernel = kernel.reopen(path).await.unwrap();
    let mut inbox = kernel.inbox(Some(start.cursor));
    let page = timeout(Duration::from_secs(5), inbox.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.era, start.era);
    assert_eq!(page.previous, Some(start.cursor));
    assert_eq!(page.cursor, CommitCursor(4));
    assert_eq!(page.hints.sessions.0 + page.hints.memory.0, 7);
    assert_ne!(page.hints.sessions, page.hints.memory);
    assert_eq!(
        kernel.match_knowledge("日历".into(), 20).await.unwrap(),
        [fact]
    );
    let current = kernel.memory(new.id).await.unwrap();
    assert_eq!(current.revision, 2);
    assert_eq!(current.tier, Tier::OwnerStated);
    assert_eq!(
        kernel
            .memories(Some(Personal), None, 10)
            .await
            .unwrap()
            .memories,
        [current]
    );
    assert!(
        kernel
            .forget(Uuid::now_v7(), new.id, Some(2))
            .await
            .unwrap()
            .forgotten
    );
    assert_eq!(inbox.next().await.unwrap().hints.memory, CommitCursor(5));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_purge_confirms_the_current_facts_and_stale_distillation_cannot_revive_them() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([vec![Mock::text("ok")]]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers(dir.path(), model),
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(id, input("owner", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    let through = rows.last().unwrap().seq;
    let rejected = kernel
        .remember(Uuid::now_v7(), Personal, Scope::Global, "declined".into())
        .await
        .unwrap();
    kernel
        .forget(Uuid::now_v7(), rejected.id, Some(1))
        .await
        .unwrap();
    let empty = kernel.purge(id, None).await.unwrap();
    let round = Distillation {
        session: id,
        from: 0,
        through,
        changes: vec![
            DistilledChange::Add {
                class: Personal,
                text: "DECLINED".into(),
                sources: vec![1],
            },
            DistilledChange::Add {
                class: Knowledge,
                text: "derived".into(),
                sources: vec![1],
            },
            DistilledChange::Add {
                class: Personal,
                text: "tea".into(),
                sources: vec![1],
            },
        ],
    };
    let result = kernel.distill(round.clone()).await.unwrap();
    assert_eq!(result.fenced, 1);
    assert_eq!(result.changed.len(), 2);
    assert_eq!(kernel.distilled_through(id).await.unwrap(), through);
    assert!(matches!(
        kernel.purge(id, Some(empty.digest)).await,
        Err(Error::Rejected(Rejection::Stale))
    ));
    let preview = kernel.purge(id, None).await.unwrap();
    assert_eq!(preview.memories.len(), 2);
    let fact = kernel
        .match_knowledge("derived".into(), 20)
        .await
        .unwrap()
        .remove(0);
    let edited = kernel
        .revise(Uuid::now_v7(), fact.id, Some(1), "owner edit".into())
        .await
        .unwrap();
    assert_eq!(kernel.clear_memory().await.unwrap(), 1);
    assert_eq!(
        kernel.memories(None, None, 100).await.unwrap().memories,
        [edited]
    );
    assert!(matches!(
        kernel.purge(id, Some(preview.digest)).await,
        Err(Error::Rejected(Rejection::Stale))
    ));
    let preview = kernel.purge(id, None).await.unwrap();
    let before = kernel.inbox(None).next().await.unwrap().cursor;
    let purged = kernel.purge(id, Some(preview.digest)).await.unwrap();
    let page = kernel.inbox(Some(before)).next().await.unwrap();
    assert_eq!(page.previous, None);
    assert_eq!(page.hints.sessions, purged.visibility_epoch);
    assert_eq!(page.hints.memory, purged.visibility_epoch);
    let batch = kernel.events_after(before.0).await.unwrap().remove(0);
    assert_eq!(batch.cursor, purged.visibility_epoch);
    assert_eq!(batch.events.len(), 2);
    for event in batch.events {
        assert!(result.changed.contains(&event.fact()));
        assert!(matches!(
            event,
            MemoryEvent::Invalidated {
                why: Why::SourcePurged,
                ..
            }
        ));
    }
    assert!(matches!(kernel.distill(round).await, Err(Error::NotFound)));
    assert!(matches!(kernel.memory(fact.id).await, Err(Error::NotFound)));
    assert!(kernel
        .match_knowledge("owner".into(), 20)
        .await
        .unwrap()
        .is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn expiry_checks_activity_and_leaves_sources_marked_until_owner_purge() {
    use crate::kernel::memory::SourceContent;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let model = MockModel::from_stream_turns([vec![Mock::text("answer")]]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        drivers(dir.path(), model),
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    kernel.set_title(id, Some("past".into())).await.unwrap();
    let stale = kernel.head(id).await.unwrap().version;
    kernel
        .submit(id, input("tea", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 1).await;
    let session = kernel.head(id).await.unwrap();
    assert!(matches!(
        kernel.expire_session(id, stale).await,
        Err(Error::Rejected(Rejection::Stale))
    ));
    kernel
        .distill(Distillation {
            session: id,
            from: 0,
            through: session.through,
            changes: vec![DistilledChange::Add {
                class: Personal,
                text: "tea".into(),
                sources: vec![1],
            }],
        })
        .await
        .unwrap();
    let item = kernel
        .memories(None, None, 10)
        .await
        .unwrap()
        .memories
        .remove(0);
    let item = kernel
        .confirm(Uuid::now_v7(), item.id, item.revision, None)
        .await
        .unwrap();
    assert_eq!(item.tier, Tier::OwnerConfirmed);
    assert_eq!(item.text, "tea");
    assert!(matches!(
        kernel
            .memory_detail(item.id)
            .await
            .unwrap()
            .sources
            .as_slice(),
        [SourceContent::Available(Record {
            entry: Entry::Input { .. },
            ..
        })]
    ));
    kernel.expire_session(id, session.version).await.unwrap();
    assert!(matches!(
        kernel.submit(id, input("another", WhenBusy::Reject)).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        kernel.history(id, None, 1).await,
        Err(Error::NotFound)
    ));
    let kernel = kernel.reopen(path).await.unwrap();
    let summary = kernel.head(id).await.unwrap();
    assert_eq!(summary.expired_at_ms, Some(500));
    assert_eq!(summary.title.as_deref(), Some("past"));
    assert_eq!(kernel.sessions().await.unwrap(), [summary]);
    let detail = kernel.memory_detail(item.id).await.unwrap();
    assert_eq!(detail.memory, item);
    assert!(matches!(
        detail.sources.as_slice(),
        [SourceContent::Expired { at_ms: 500 }]
    ));
    let preview = kernel.purge(id, None).await.unwrap();
    assert_eq!(preview.memories.get(&item.id), Some(&item.revision));
    kernel.purge(id, Some(preview.digest)).await.unwrap();
    assert!(matches!(
        kernel.memory_detail(item.id).await,
        Err(Error::NotFound)
    ));
    assert!(kernel.sessions().await.unwrap().is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn confirmation_pins_the_revision_and_exposes_only_scoped_owner_facts() {
    use miumiu_core::alignment::{
        CardScope,
        FactClass::{Feedback, Project},
        OwnerTier,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        drivers(
            dir.path(),
            MockModel::from_stream_turns([vec![Mock::text("ok")]]),
        ),
    )
    .unwrap();
    let scope = CardScope {
        project: Some("alpha".into()),
    };
    let mut open = chat(dir.path());
    open.project.clone_from(&scope.project);
    let id = kernel.open(open).await.unwrap();
    kernel
        .submit(id, input("owner", WhenBusy::Reject))
        .await
        .unwrap();
    let through = through_turn(&mut kernel.watch(id, None), 1)
        .await
        .last()
        .unwrap()
        .seq;
    assert!(matches!(
        kernel
            .remember(Uuid::now_v7(), Project, Scope::Global, "invalid".into())
            .await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let other = kernel
        .remember(
            Uuid::now_v7(),
            Personal,
            Scope::Project("beta".into()),
            "other".into(),
        )
        .await
        .unwrap();
    let feedback = kernel
        .remember(Uuid::now_v7(), Feedback, Scope::Global, "correction".into())
        .await
        .unwrap();
    kernel
        .remember(Uuid::now_v7(), Knowledge, Scope::Global, "knowledge".into())
        .await
        .unwrap();
    kernel
        .distill(Distillation {
            session: id,
            from: 0,
            through,
            changes: vec![DistilledChange::Add {
                class: Project,
                text: "pending".into(),
                sources: vec![1],
            }],
        })
        .await
        .unwrap();
    let pending = kernel
        .memories(Some(Project), None, 1)
        .await
        .unwrap()
        .memories
        .remove(0);
    assert_eq!(pending.scope, Scope::Project("alpha".into()));
    assert_eq!(pending.tier, Tier::Observed);
    let (before, basis) = kernel.card_facts(scope.clone()).await.unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].id, feedback.id);
    assert_eq!(before[0].tier, OwnerTier::Stated);
    assert!(matches!(
        kernel.confirm(Uuid::now_v7(), pending.id, 0, None).await,
        Err(Error::MemoryConflict { current: 1 })
    ));
    let op = Uuid::now_v7();
    let confirmed = kernel
        .confirm(op, pending.id, 1, Some("reviewed".into()))
        .await
        .unwrap();
    assert_eq!(confirmed.tier, Tier::OwnerConfirmed);
    assert_eq!(confirmed.revision, 2);
    assert_eq!(confirmed.sources, pending.sources);
    assert_eq!(kernel.clear_memory().await.unwrap(), 0);
    let kernel = kernel.reopen(path).await.unwrap();
    assert_eq!(
        kernel
            .confirm(op, pending.id, 1, Some("reviewed".into()))
            .await
            .unwrap(),
        confirmed
    );
    assert!(matches!(
        kernel.confirm(Uuid::now_v7(), pending.id, 2, None).await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let batches = kernel.events_after(basis).await.unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0].events,
        [MemoryEvent::Confirmed { fact: pending.id }]
    );
    let (facts, next) = kernel.card_facts(scope.clone()).await.unwrap();
    assert_eq!(
        next,
        kernel.inbox(None).next().await.unwrap().hints.memory.0
    );
    assert_eq!(facts.len(), 2);
    assert_eq!(facts[0], before[0]);
    assert_eq!(facts[1].tier, OwnerTier::Confirmed);
    assert_eq!(facts[1].statement, "reviewed");
    let (global, _) = kernel.card_facts(CardScope::default()).await.unwrap();
    assert_eq!(global, before);
    assert!(facts.iter().all(|f| f.id != other.id));
    let preview = kernel.purge(id, None).await.unwrap();
    kernel.purge(id, Some(preview.digest)).await.unwrap();
    assert_eq!(kernel.card_facts(scope).await.unwrap().0, before);
    assert_eq!(
        kernel.events_after(next).await.unwrap()[0].events,
        [MemoryEvent::Invalidated {
            fact: pending.id,
            tier: Tier::OwnerConfirmed,
            class: Project,
            scope: pending.scope,
            why: Why::SourcePurged
        }]
    );
    kernel.shutdown().await.unwrap();
}

mod upkeep;
#[tokio::test]
async fn purge_withdraws_shared_cards_from_live_and_reopened_heads_without_resetting_plan() {
    use miumiu_core::permission::InteractionMode;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let model = MockModel::from_stream_turns((0..4).map(|_| vec![Mock::text("ok")]));
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        drivers(dir.path(), model.clone()),
    )
    .unwrap();
    let source = kernel.open(chat(dir.path())).await.unwrap();
    let through = results::submit(&kernel, source, "source of the fact", 1)
        .await
        .last()
        .unwrap()
        .seq;
    let marker = "withdraw-this-card";
    let proposal = kernel
        .distill(Distillation {
            session: source,
            from: 0,
            through,
            changes: vec![DistilledChange::Add {
                class: Personal,
                text: marker.into(),
                sources: vec![1],
            }],
        })
        .await
        .unwrap();
    let fact = proposal.changed[0];
    kernel.confirm(Uuid::now_v7(), fact, 1, None).await.unwrap();

    let mut open = chat(dir.path());
    open.disclose_memory = true;
    let live = kernel.open(open).await.unwrap();
    let fork = kernel.fork(live, 0).await.unwrap();
    let mut plan = chat(dir.path()).mode;
    plan.interaction = InteractionMode::Plan;
    kernel.change_mode(live, ask_mode(plan)).await.unwrap();
    results::submit(&kernel, live, "before", 1).await;
    let before = kernel.head(live).await.unwrap().head;
    let blob = before.owner_card.unwrap();
    assert!(before.card_facts.contains(&fact));
    assert!(model.requests()[1]
        .system
        .as_deref()
        .unwrap()
        .contains("[confirmed]"));
    assert!(model.requests()[1]
        .system
        .as_deref()
        .unwrap()
        .contains(marker));
    assert_eq!(
        kernel
            .reader
            .read(move |db| Ok(db.blob_refcount(blob)?))
            .await
            .unwrap(),
        2
    );

    let preview = kernel.purge(source, None).await.unwrap();
    kernel.purge(source, Some(preview.digest)).await.unwrap();
    for id in [live, fork] {
        let head = kernel.head(id).await.unwrap().head;
        assert_eq!(head.spec.epoch, before.spec.epoch);
        assert_eq!(head.owner_card, None);
    }
    assert!(kernel
        .reader
        .read(move |db| Ok(db.blob(blob)?.is_none()))
        .await
        .unwrap());
    results::submit(&kernel, live, "after", 2).await;
    let kernel = kernel.reopen(path).await.unwrap();
    assert_eq!(
        kernel.head(live).await.unwrap().mode.interaction,
        InteractionMode::Plan
    );
    results::submit(&kernel, fork, "after reopen", 1).await;
    for request in &model.requests()[2..] {
        assert_eq!(request.system.as_deref(), Some("Test instructions"));
        assert!(request
            .messages
            .iter()
            .all(|m| !m.text_estimate().contains(marker)));
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn memory_delta_waits_for_the_next_owner_turn_and_never_repeats_a_withdrawn_statement() {
    use miumiu_core::{
        alignment::{MemoryDelta, MAX_MEMORY_DELTA_BYTES},
        entry::{Author, ContextKind},
    };
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let echo = Arc::new(Echo::read());
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call("a", "echo", json!({"text":"block"}))],
        vec![Mock::text("first")],
        vec![Mock::text("quoted")],
        vec![Mock::text("next")],
        vec![Mock::text("withdrawn")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let mut open = chat(dir.path());
    open.disclose_memory = true;
    let id = kernel.open(open).await.unwrap();
    kernel
        .submit(id, input("first", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), echo.entered.notified())
        .await
        .unwrap();
    let fact = kernel
        .remember(Uuid::now_v7(), Personal, Scope::Global, "obsolete".into())
        .await
        .unwrap();
    kernel
        .revise(
            Uuid::now_v7(),
            fact.id,
            Some(1),
            "current preference".into(),
        )
        .await
        .unwrap();
    kernel
        .remember(
            Uuid::now_v7(),
            Personal,
            Scope::Project("elsewhere".into()),
            "wrong scope".into(),
        )
        .await
        .unwrap();
    kernel
        .remember(
            Uuid::now_v7(),
            Knowledge,
            Scope::Global,
            "no knowledge".into(),
        )
        .await
        .unwrap();
    echo.release.notify_one();
    through_turn(&mut kernel.watch(id, None), 1).await;
    let mut quote = input("excerpt", WhenBusy::Reject);
    quote.author = Author::Quote;
    kernel.submit(id, quote).await.unwrap();
    through_turn(&mut kernel.watch(id, None), 2).await;
    let rows = results::submit(&kernel, id, "next owner", 3).await;
    let delta = |row: &Record| match &row.entry {
        Entry::Context {
            kind: ContextKind::MemoryDelta,
            text,
        } => Some(MemoryDelta::decode(text).unwrap()),
        _ => None,
    };
    let first = delta(&rows[1]).unwrap();
    assert_eq!(
        first.through(),
        kernel.inbox(None).next().await.unwrap().hints.memory.0
    );
    assert!(first.text().len() <= MAX_MEMORY_DELTA_BYTES);
    assert!(first.text().contains("current preference"));
    for hidden in ["obsolete", "wrong scope", "no knowledge"] {
        assert!(!first.text().contains(hidden));
    }
    let requests = model.requests();
    for request in &requests[..3] {
        assert!(request
            .messages
            .iter()
            .all(|m| !m.text_estimate().contains("current preference")));
    }
    assert_eq!(
        requests[3].messages.last().unwrap().text_estimate(),
        first.text()
    );
    kernel
        .forget(Uuid::now_v7(), fact.id, Some(2))
        .await
        .unwrap();
    let rows = results::submit(&kernel, id, "after forget", 4).await;
    let removed = delta(&rows[1]).unwrap();
    assert!(removed
        .text()
        .contains(&format!("Withdrawn ({:08x})", fact.id.as_u128() as u32)));
    assert!(!removed.text().contains("current preference"));
    assert!(removed.through() > first.through());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicate_model_remember_succeeds_without_a_cursor() {
    use crate::kernel::memory::ModelMemory;
    let dir = tempfile::tempdir().unwrap();
    let echo = Arc::new(Echo::read());
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call(
            "a",
            "echo",
            serde_json::json!({"text":"block"}),
        )],
        vec![Mock::text("ok")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let mut open = chat(dir.path());
    open.disclose_memory = true;
    let id = kernel.open(open).await.unwrap();
    kernel
        .submit(id, input("tea", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), echo.entered.notified())
        .await
        .unwrap();
    let head = kernel.head(id).await.unwrap().head;
    let memory =
        ModelMemory::for_turn(&kernel.reader, &kernel.writer, &head.spec, Some(1), 1).unwrap();
    assert!(memory
        .remember("green tea".into(), Personal)
        .await
        .unwrap()
        .contains("proposed"));
    let before = kernel.inbox(None).next().await.unwrap().cursor;
    assert_eq!(
        memory
            .remember(" GREEN\u{3000}Tea ".into(), Personal)
            .await
            .unwrap(),
        "Already in memory; nothing proposed."
    );
    assert_eq!(kernel.inbox(None).next().await.unwrap().cursor, before);
    assert_eq!(
        kernel
            .memories(None, None, 10)
            .await
            .unwrap()
            .memories
            .len(),
        1
    );
    echo.release.notify_one();
    through_turn(&mut kernel.watch(id, None), 1).await;
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn merge_confirmation_and_undo_publish_opposite_card_deltas_and_stale_basis_conflicts() {
    use crate::kernel::memory::{delta, MergeBasis};
    use miumiu_core::alignment::{AlignmentProvider, CardChange, CardFact, CardScope};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Changes(Mutex<Vec<CardChange>>);

    impl AlignmentProvider for Changes {
        fn card(&self, _: &[CardFact], _: &CardScope) -> Vec<String> {
            vec![]
        }

        fn delta(&self, changes: &[CardChange]) -> Vec<String> {
            self.0.lock().unwrap().extend_from_slice(changes);
            vec![]
        }
    }

    async fn changes(kernel: &Kernel, after: u64) -> Vec<CardChange> {
        kernel
            .reader
            .read(move |db| {
                let provider = Changes::default();
                delta(db, &CardScope::default(), after, &provider)?;
                Ok(provider.0.into_inner().unwrap())
            })
            .await
            .unwrap()
    }

    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([vec![Mock::text("ok")]]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers(dir.path(), model),
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    let through = results::submit(&kernel, id, "owner", 1)
        .await
        .last()
        .unwrap()
        .seq;
    let a = kernel
        .remember(Uuid::now_v7(), Personal, Scope::Global, "one".into())
        .await
        .unwrap();
    let b = kernel
        .remember(Uuid::now_v7(), Personal, Scope::Global, "two".into())
        .await
        .unwrap();
    let c = kernel
        .remember(
            Uuid::now_v7(),
            Personal,
            Scope::Global,
            "independent".into(),
        )
        .await
        .unwrap();
    let proposal = |ids: &[Uuid], text: &str| DistilledChange::Merge {
        merges: ids
            .iter()
            .map(|&id| MergeBasis { id, revision: 1 })
            .collect(),
        text: text.into(),
        sources: vec![],
    };
    let proposed = kernel
        .distill(Distillation {
            session: id,
            from: 0,
            through,
            changes: vec![
                proposal(&[a.id, b.id], "combined"),
                proposal(&[c.id], "changed"),
            ],
        })
        .await
        .unwrap();
    let m = proposed.changed[0];
    assert_eq!(
        kernel.memory_detail(m).await.unwrap().merged,
        [(a.clone(), true), (b.clone(), true)]
    );
    kernel
        .revise(Uuid::now_v7(), c.id, Some(1), "edited".into())
        .await
        .unwrap();
    let stale = kernel.memory_detail(proposed.changed[1]).await.unwrap();
    assert!(matches!(stale.merged.as_slice(), [(member, false)] if member.text == "edited"));
    assert!(matches!(
        kernel
            .confirm(Uuid::now_v7(), proposed.changed[1], 1, None)
            .await,
        Err(Error::Rejected(Rejection::Conflict))
    ));
    let (originals, before) = kernel.card_facts(CardScope::default()).await.unwrap();
    let confirmed = kernel.confirm(Uuid::now_v7(), m, 1, None).await.unwrap();
    let (merged, after) = kernel.card_facts(CardScope::default()).await.unwrap();
    let combined = merged.iter().find(|f| f.id == m).unwrap();
    assert_eq!(
        changes(&kernel, before).await,
        [
            CardChange::Withdrawn(a.id),
            CardChange::Withdrawn(b.id),
            CardChange::Upsert(combined.clone()),
        ]
    );
    let undone = kernel
        .undo_merge(Uuid::now_v7(), m, confirmed.revision)
        .await
        .unwrap();
    assert!(undone.forgotten);
    let upsert = |id| CardChange::Upsert(originals.iter().find(|f| f.id == id).unwrap().clone());
    assert_eq!(
        changes(&kernel, after).await,
        [CardChange::Withdrawn(m), upsert(a.id), upsert(b.id),]
    );
    assert_eq!(
        kernel.card_facts(CardScope::default()).await.unwrap().0,
        originals
    );
    kernel.shutdown().await.unwrap();
}
