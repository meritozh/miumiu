use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::{decide::ReceiptStatus, render::render, session::BlobRef};
use serde_json::json;

#[tokio::test]
async fn fork_owns_the_same_prefix_and_purge_retires_only_confirmed_sources() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let body = "data".repeat(1200);
    let blob = BlobRef::of(body.as_bytes());
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call("a", "echo", json!({"text":body}))],
        vec![Mock::text("answer")],
        vec![Mock::text("changed")],
        vec![Mock::text("branch")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            tools: Arc::new(Echo::read()),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    let sub = input("source", WhenBusy::Reject);
    kernel.submit(id, sub.clone()).await.unwrap();
    let first = through_turn(&mut kernel.watch(id, None), 1).await;
    let at = first.last().unwrap().seq;
    assert!(matches!(
        kernel.fork(id, 2).await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let initial = kernel.purge(id, None).await.unwrap();
    let branch = kernel.fork(id, at).await.unwrap();
    assert!(matches!(
        kernel.purge(id, Some(initial.digest)).await,
        Err(Error::Rejected(Rejection::Stale))
    ));
    let preview = kernel.purge(id, None).await.unwrap();
    assert_eq!(preview.sessions, [id]);
    assert_eq!(preview.forks, [branch]);
    assert!(!preview.purged);
    kernel
        .reader
        .read(move |db| {
            let plan = |id| {
                render(
                    &db.head(id).unwrap().unwrap(),
                    &db.session(id).unwrap().unwrap().window,
                )
            };
            assert_eq!(plan(id), plan(branch));
            assert_eq!(db.actor_root(branch)?, Some(branch));
            assert_eq!(db.blob_refcount(blob)?, 2);
            Ok(())
        })
        .await
        .unwrap();
    kernel
        .submit(id, input("append", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, Some(at)), 2).await;
    assert!(matches!(
        kernel.purge(id, Some(preview.digest)).await,
        Err(Error::Rejected(Rejection::Stale))
    ));
    let preview = kernel.purge(id, None).await.unwrap();
    let mut watch = kernel.watch(id, None);
    let before = watch.next().await.unwrap().cursor;
    let purged = kernel.purge(id, Some(preview.digest)).await.unwrap();
    assert!(purged.purged && purged.visibility_epoch > before);
    assert_eq!(
        kernel.inbox(Some(before)).next().await.unwrap().previous,
        None
    );
    assert!(matches!(watch.next().await, Err(Error::NotFound)));
    assert!(matches!(
        kernel.submit(id, sub.clone()).await,
        Err(Error::Rejected(Rejection::Gone))
    ));
    assert!(matches!(
        kernel.submit(id, input("fresh", WhenBusy::Reject)).await,
        Err(Error::NotFound)
    ));
    let kernel = kernel.reopen(path.clone()).await.unwrap();
    assert_eq!(
        kernel.visibility_epoch().await.unwrap(),
        purged.visibility_epoch
    );
    assert!(matches!(
        kernel.submit(id, sub.clone()).await,
        Err(Error::Rejected(Rejection::Gone))
    ));
    kernel
        .reader
        .read(move |db| {
            assert!(db.session(id)?.is_none());
            assert_eq!(
                db.receipt(id, sub.receipt)?.unwrap().status,
                ReceiptStatus::Tombstone
            );
            assert_eq!(db.blob_refcount(blob)?, 1);
            assert_eq!(db.blob(blob)?.unwrap(), body.as_bytes());
            Ok(())
        })
        .await
        .unwrap();
    kernel
        .submit(branch, input("continue", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(branch, Some(at)), 2).await;
    assert_eq!(model.request_count(), 4);
    let preview = kernel.purge(branch, None).await.unwrap();
    kernel.purge(branch, Some(preview.digest)).await.unwrap();
    kernel.shutdown().await.unwrap();
    let db = mmdb::Store::open(path).unwrap().snapshot();
    assert_eq!(db.blob_refcount(blob).unwrap(), 0);
    assert!(db.blob(blob).unwrap().is_none());
    assert_eq!(db.sessions().count(), 0);
}

#[tokio::test]
async fn previews_list_live_blockers_and_unresolved_effects_prevent_purge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let echo = Arc::new(Echo::default());
    let model =
        MockModel::from_stream_turns([vec![Mock::tool_call("a", "echo", json!({"text":"block"}))]]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let root = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(root, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), echo.entered.notified())
        .await
        .unwrap();
    let preview = kernel.purge(root, None).await.unwrap();
    assert_eq!(preview.blocked, [root]);
    assert!(matches!(
        kernel.purge(root, Some(preview.digest)).await,
        Err(Error::Rejected(Rejection::Busy))
    ));
    let kernel = kernel.reopen(path).await.unwrap();
    let preview = kernel.purge(root, None).await.unwrap();
    assert_eq!(preview.blocked, [root]);
    assert!(matches!(
        kernel.purge(root, Some(preview.digest)).await,
        Err(Error::Rejected(Rejection::Busy))
    ));
    let gate = kernel.inbox(None).next().await.unwrap().gates[0].0;
    kernel
        .resolve(gate, "verified".into(), Resolution::Absent)
        .await
        .unwrap();
    let preview = kernel.purge(root, None).await.unwrap();
    assert!(preview.blocked.is_empty());
    kernel.purge(root, Some(preview.digest)).await.unwrap();
    assert_eq!(
        kernel
            .reader
            .read(|db| Ok(db.gates().count()))
            .await
            .unwrap(),
        0
    );
    kernel.shutdown().await.unwrap();
}
