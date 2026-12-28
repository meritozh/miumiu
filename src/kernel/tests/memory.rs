use super::*;
use crate::kernel::memory::{
    Distillation, DistilledChange,
    MemoryClass::{Knowledge, Personal},
    Origin,
};
use crate::llm::providers::mock::MockStreamEvent as Mock;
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
    let new = kernel.remember(op, Personal, "tea".into()).await.unwrap();
    assert_eq!(
        new,
        kernel.remember(op, Personal, "tea".into()).await.unwrap()
    );
    assert!(matches!(
        kernel.remember(op, Personal, "changed".into()).await,
        Err(Error::Rejected(Rejection::Conflict))
    ));
    assert!(matches!(
        kernel.remember(Uuid::now_v7(), Knowledge, " ".into()).await,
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
        kernel.remember(Uuid::now_v7(), Knowledge, "日历".into())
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
    assert_eq!(current.origin, Origin::Owner);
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
    let empty = kernel.purge(id, None).await.unwrap();
    let round = Distillation {
        session: id,
        from: 0,
        through,
        changes: vec![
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
    kernel.distill(round.clone()).await.unwrap();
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
    assert!(matches!(kernel.distill(round).await, Err(Error::NotFound)));
    assert!(matches!(kernel.memory(fact.id).await, Err(Error::NotFound)));
    assert!(kernel
        .match_knowledge("owner".into(), 20)
        .await
        .unwrap()
        .is_empty());
    kernel.shutdown().await.unwrap();
}
