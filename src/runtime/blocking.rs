//! Storage jobs keep an owner until the blocking closure actually returns,
//! including when its async caller has already been cancelled.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::{sync::Notify, task::JoinError};

#[derive(Default)]
pub(crate) struct BlockingTasks {
    active: AtomicUsize,
    changed: Notify,
}
struct Lease(Arc<BlockingTasks>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
        self.0.changed.notify_waiters();
    }
}
impl BlockingTasks {
    pub async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        call: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, JoinError> {
        self.active.fetch_add(1, Ordering::AcqRel);
        let lease = Lease(self.clone());
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            call()
        })
        .await
    }

    /// Call after preventing new owned jobs. Concurrent drains may observe
    /// unrelated shared-context jobs, but never abandon an existing one.
    pub async fn drain(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            changed.await;
        }
    }
}
