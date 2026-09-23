//! P1-3 regression: the out-of-band `WorkingContextStore` attach performed by
//! `WorkingContextAttachPlugin` must be reversible on shutdown. Nucleus unwinds
//! effects when a fiber unloads (App::shutdown unloads root fibers in reverse
//! mount order); this test proves the attach's disposer actually detaches.

use std::sync::Arc;

use mmdb::native_memory::MemoryDatabase;
use nucleus_core::{App, Plugin};
use plugin_context::{
    ContextCoordinator, FilesystemWorkingContextLease, WorkingContextAttachPlugin,
    WorkingContextStore, CONTEXT, WORKING_CONTEXT,
};
use plugin_store::RuntimeStore;

fn make_coordinator(tmp: &tempfile::TempDir) -> Arc<ContextCoordinator> {
    let database = Arc::new(MemoryDatabase::create_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    ContextCoordinator::new(database, runtime).unwrap()
}

fn make_store(tmp: &tempfile::TempDir) -> Arc<WorkingContextStore> {
    let lease = Arc::new(FilesystemWorkingContextLease::new(
        tmp.path().join("working_context"),
    ));
    Arc::new(
        WorkingContextStore::persistent(lease, || chrono::Utc::now().timestamp_millis()).unwrap(),
    )
}

#[tokio::test]
async fn attach_is_documented_on_shutdown() {
    let tmp = tempfile::tempdir().unwrap();
    let coordinator = make_coordinator(&tmp);
    let store = make_store(&tmp);

    // Sanity: nothing attached initially.
    assert!(!coordinator.working_context_attached());

    let app = App::new();
    let ctx = app.context();
    ctx.provide_key(CONTEXT, coordinator.clone()).await.unwrap();
    ctx.provide_key(WORKING_CONTEXT, store).await.unwrap();

    // apply attaches the store out-of-band.
    WorkingContextAttachPlugin.apply(ctx.clone()).await.unwrap();
    assert!(
        coordinator.working_context_attached(),
        "attach should wire the store into the coordinator"
    );

    // Shutdown unwinds the fiber's effects, including the detach disposer.
    let _ = app.shutdown().await;
    assert!(
        !coordinator.working_context_attached(),
        "after shutdown the working-context attach must be undone (detached)"
    );
}

#[tokio::test]
async fn remount_after_shutdown_is_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let coordinator = make_coordinator(&tmp);

    // First mount + shutdown.
    {
        let store = make_store(&tmp);
        let app = App::new();
        let ctx = app.context();
        ctx.provide_key(CONTEXT, coordinator.clone()).await.unwrap();
        ctx.provide_key(WORKING_CONTEXT, store).await.unwrap();
        WorkingContextAttachPlugin.apply(ctx).await.unwrap();
        assert!(coordinator.working_context_attached());
        let _ = app.shutdown().await;
        assert!(!coordinator.working_context_attached());
    }

    // Re-mount: must not panic, must re-attach cleanly (no stale state).
    let store = make_store(&tmp);
    let app = App::new();
    let ctx = app.context();
    ctx.provide_key(CONTEXT, coordinator.clone()).await.unwrap();
    ctx.provide_key(WORKING_CONTEXT, store).await.unwrap();
    WorkingContextAttachPlugin.apply(ctx.clone()).await.unwrap();
    assert!(
        coordinator.working_context_attached(),
        "re-mount should attach cleanly after a prior shutdown"
    );

    let _ = app.shutdown().await;
    assert!(!coordinator.working_context_attached());
}
