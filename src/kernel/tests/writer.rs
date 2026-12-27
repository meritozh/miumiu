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
