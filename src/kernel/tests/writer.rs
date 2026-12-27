use super::*;
use std::sync::Mutex;

#[tokio::test]
async fn open_publishes_the_committed_head_and_resume_does_not_pin_the_lease() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let kernel = Kernel::start(
        mmdb::Store::create(&root).unwrap(),
        drivers(dir.path(), MockModel::default()),
    )
    .unwrap();
    let (first, second) =
        tokio::join!(kernel.open(chat(dir.path())), kernel.open(chat(dir.path())));
    let id = first.unwrap();
    assert_ne!(id, second.unwrap());
    assert_eq!(id.0.get_version_num(), 7);
    let mut watch = kernel.watch(id, None);
    let page = watch.next().await.unwrap();
    assert!(page.records.is_empty());
    assert_eq!(page.head.unwrap().spec.id, id);
    assert_eq!(page.cursor, CommitCursor(2));
    assert_eq!(page.through, 0);
    assert!(matches!(
        kernel.watch(SessionId(Uuid::now_v7()), None).next().await,
        Err(Error::NotFound)
    ));
    let kernel = kernel.reopen(root.clone()).await.unwrap();
    assert!(matches!(watch.next().await, Err(Error::Stopped)));
    let reset = kernel.watch(id, Some(999)).next().await.unwrap();
    assert_eq!(reset.era, page.era);
    assert!(reset.head.is_some());
    kernel.shutdown().await.unwrap();
    let store = mmdb::Store::open(root).unwrap();
    assert_eq!(store.snapshot().cursor().unwrap(), CommitCursor(2));
}

#[tokio::test]
async fn ambiguous_store_failure_fences_all_writes_until_an_explicit_reopen() {
    for after_write in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let attempted = Arc::new(Mutex::new(None));
        let observer = attempted.clone();
        let fault = FaultStore {
            inner: mmdb::Store::create(&root).unwrap(),
            fail: Box::new(move |batch| {
                *observer.lock().unwrap() = Some(batch[0].session);
                true
            }),
            after_write,
        };
        let kernel = Kernel::start(fault, drivers(dir.path(), MockModel::default())).unwrap();
        assert!(matches!(
            kernel.open(chat(dir.path())).await,
            Err(Error::Store(StoreError::Io(_)))
        ));
        let id = attempted.lock().unwrap().unwrap();
        assert_eq!(*kernel.writer.published.borrow(), CommitCursor(0));
        assert!(matches!(
            kernel.open(chat(dir.path())).await,
            Err(Error::Stopped)
        ));
        assert!(matches!(
            kernel.watch(id, None).next().await,
            Err(Error::Stopped)
        ));
        let kernel = kernel.reopen(root).await.unwrap();
        let seen = kernel.watch(id, None).next().await;
        if after_write {
            assert_eq!(seen.unwrap().cursor, CommitCursor(1));
        } else {
            assert!(matches!(seen, Err(Error::NotFound)));
        }
        kernel.shutdown().await.unwrap();
    }
}

#[test]
fn closing_the_last_channel_joins_the_writer_without_a_drop_commit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = mmdb::Store::create(&root).unwrap();
    let (writer, thread) = Committer::start(
        Arc::new(store),
        &Supervisor::default(),
        drivers(dir.path(), MockModel::default()),
    )
    .unwrap();
    drop(writer);
    thread.join().unwrap();
    assert_eq!(
        mmdb::Store::open(root)
            .unwrap()
            .snapshot()
            .cursor()
            .unwrap(),
        CommitCursor(0)
    );
}

#[tokio::test]
async fn a_draft_only_commit_reaches_a_watch_resumed_at_the_tip() {
    use crate::agents::acp::peer::{Prompted, Script};
    use miumiu_core::entry::ExternalUpdate;
    use tokio::time::{timeout, Duration};

    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let (drivers, _) = external::peer(
        dir.path(),
        Script::answering([Prompted::Held {
            chunk: "preview",
            release: release.clone(),
        }]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(external::expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("review", WhenBusy::Reject))
        .await
        .unwrap();
    let mut log = kernel.watch(id, None);
    let tip = timeout(Duration::from_secs(10), async {
        loop {
            let page = log.next().await.unwrap();
            if page.records.iter().any(|r| {
                matches!(
                    r.entry,
                    Entry::External {
                        update: ExternalUpdate::Accepted { .. },
                        ..
                    }
                )
            }) {
                break page.through;
            }
        }
    })
    .await
    .unwrap();
    let mut resumed = kernel.watch(id, Some(tip));
    let (preview, draft) = timeout(Duration::from_secs(10), resumed.next_with_drafts())
        .await
        .expect("draft was invisible at the current log sequence")
        .unwrap();
    assert_eq!(preview.previous, Some(tip));
    assert_eq!(preview.through, tip);
    assert!(preview.records.is_empty());
    assert_eq!(
        draft,
        Some(Draft {
            turn: 1,
            text: "preview".into()
        })
    );
    let inbox = kernel.inbox(None).next().await.unwrap();
    assert!(
        inbox.cursor < preview.cursor,
        "buffered drafts must not become resume tokens"
    );
    // Other sessions also advance the global cursor. Their commits cannot
    // repeat the same preview on this session.
    kernel.open(chat(dir.path())).await.unwrap();
    release.notify_one();
    let (settled, draft) = timeout(Duration::from_secs(10), resumed.next_with_drafts())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.previous, Some(tip));
    assert_eq!(settled.records.first().unwrap().seq, tip + 1);
    assert!(draft.is_none());
    through_turn(&mut log, 1).await;
    kernel.shutdown().await.unwrap();
}
