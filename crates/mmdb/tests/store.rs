use miumiu_core::session::SessionId;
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
        require_managed_store(&root, "mmdb-v8")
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
    StoreManifest::new(mmdb::DATABASE_FORMAT_ID, Default::default())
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
