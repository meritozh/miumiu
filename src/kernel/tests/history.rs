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
    let other = kernel.open(chat(dir.path())).await.unwrap();
    let original = kernel.head(id).await.unwrap();
    assert_eq!(original.through, at);
    assert_eq!(kernel.blob(id, blob).await.unwrap(), body.as_bytes());
    for (session, key) in [
        (other, blob),
        (id, original.head.system),
        (id, original.head.tools),
    ] {
        assert!(matches!(
            kernel.blob(session, key).await,
            Err(Error::NotFound)
        ));
    }
    let cursor = kernel.inbox(None).next().await.unwrap().cursor;
    kernel.set_title(id, Some("my title".into())).await.unwrap();
    let page = kernel.inbox(Some(cursor)).next().await.unwrap();
    assert_eq!(page.hints.sessions, page.cursor);
    let renamed = kernel.head(id).await.unwrap();
    assert_eq!(renamed.title.as_deref(), Some("my title"));
    assert_eq!(renamed.head, original.head);
    assert!(kernel.sessions().await.unwrap().contains(&renamed));
    assert_eq!(kernel.watch(id, None).next().await.unwrap().records, first);
    let mut all = vec![];
    let mut before = None;
    loop {
        let mut page = kernel.history(id, before, 2).await.unwrap();
        assert!(page.records.len() <= 2);
        page.records.append(&mut all);
        all = page.records;
        before = page.before;
        if before.is_none() {
            break;
        }
    }
    assert_eq!(all, first);
    assert!(kernel
        .history(id, Some(1), 2)
        .await
        .unwrap()
        .records
        .is_empty());
    assert!(matches!(
        kernel.history(id, None, 0).await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let initial = kernel.purge(id, None).await.unwrap();
    let branch = kernel.fork(id, at).await.unwrap();
    let copied = kernel.search_sessions("source".into(), 10).await.unwrap();
    assert_eq!(copied.hits.len(), 2);
    for root in [id, branch] {
        assert!(copied
            .hits
            .iter()
            .any(|hit| hit.root == root && hit.excerpt.as_deref() == Some("source")));
    }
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
    assert!(matches!(kernel.blob(id, blob).await, Err(Error::NotFound)));
    assert!(matches!(
        kernel.set_title(id, Some("late".into())).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(kernel.head(id).await, Err(Error::NotFound)));
    assert_eq!(kernel.blob(branch, blob).await.unwrap(), body.as_bytes());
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
    let remaining = kernel.search_sessions("source".into(), 10).await.unwrap();
    assert_eq!(remaining.hits.len(), 1);
    assert_eq!(remaining.hits[0].root, branch);
    assert_eq!(remaining.hits[0].excerpt.as_deref(), Some("source"));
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
    let preview = kernel.purge(other, None).await.unwrap();
    kernel.purge(other, Some(preview.digest)).await.unwrap();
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
    assert_eq!(kernel.gates().await.unwrap()[0].0, gate);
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

#[tokio::test]
async fn forks_can_drop_memory_but_cannot_restore_it() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers(dir.path(), MockModel::default()),
    )
    .unwrap();
    let parent = kernel.open(chat(dir.path())).await.unwrap();
    let mut open = chat(dir.path());
    open.features = open.features.without("private", KNOWLEDGE_MEMORY).unwrap();
    let features = open.features.clone();
    let private = kernel.fork_with(parent, 0, open).await.unwrap();
    let exact = kernel.fork(private, 0).await.unwrap();
    for id in [private, exact] {
        assert_eq!(kernel.head(id).await.unwrap().head.spec.features, features);
        assert!(matches!(
            kernel.fork_with(id, 0, chat(dir.path())).await,
            Err(Error::Rejected(Rejection::InvalidInput))
        ));
    }
    assert_eq!(kernel.sessions().await.unwrap().len(), 3);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_fork_rebinds_the_head_without_reviving_a_previous_epochs_mode() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers(dir.path(), MockModel::default()),
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .change_mode(id, ask_mode(EffectiveMode::default()))
        .await
        .unwrap();
    let mut limited = control::required(dir.path());
    limited.model.id = "another model".into();
    limited.project = Some("project".into());
    let ceiling = limited.mode;
    let branch = kernel.fork_with(id, 1, limited).await.unwrap();
    let head = kernel.head(branch).await.unwrap();
    assert_eq!(head.head.spec.epoch, 2);
    assert_eq!(head.head.spec.session_root, branch);
    assert_eq!(head.head.spec.forked_from, Some((id, 1)));
    assert_eq!(head.head.spec.model.id, "another model");
    assert_eq!(head.head.spec.project.as_deref(), Some("project"));
    assert_eq!(head.mode, ceiling);
    assert_eq!(kernel.head(id).await.unwrap().head.spec.epoch, 1);
    let warm = kernel.fork(branch, 1).await.unwrap();
    assert_eq!(kernel.head(warm).await.unwrap().mode, ceiling);
    assert!(matches!(
        kernel.change_mode(warm, ask_mode(EffectiveMode::default())).await,
        Err(Error::Rejected(Rejection::NeedsBranch(_)))
    ));
    let external = kernel
        .fork_with(id, 1, external::expert(dir.path()))
        .await
        .unwrap();
    assert!(matches!(
        kernel.head(external).await.unwrap().head.spec.agent,
        AgentRef::External { .. }
    ));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn media_requires_matching_bytes_and_commits_with_the_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let model = MockModel::from_stream_turns([vec![Mock::text("received")]]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        drivers(dir.path(), model),
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    let bytes = b"image data".to_vec();
    let blob = BlobRef::of(&bytes);
    let mut message = input("look", WhenBusy::Reject);
    message.parts.push(Part::Media {
        mime: "image/png".into(),
        blob,
    });
    let send = || kernel.submit_with_media(id, message.clone(), [(blob, bytes.clone())].into());
    assert!(matches!(
        kernel
            .submit_with_media(id, message.clone(), [(blob, vec![0])].into())
            .await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let receipt = send().await.unwrap();
    assert_eq!(send().await.unwrap(), receipt);
    through_turn(&mut kernel.watch(id, None), 1).await;
    let other = kernel.open(chat(dir.path())).await.unwrap();
    assert!(matches!(
        kernel.submit(other, message).await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let kernel = kernel.reopen(path).await.unwrap();
    assert_eq!(kernel.blob(id, blob).await.unwrap(), bytes);
    assert!(matches!(
        kernel.blob(other, blob).await,
        Err(Error::NotFound)
    ));
    kernel.shutdown().await.unwrap();
}
