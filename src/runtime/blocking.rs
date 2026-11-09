//! Storage jobs keep an owner until the blocking closure actually returns,
//! including when its async caller has already been cancelled.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::{sync::Notify, task::JoinError};

// Every blocking closure started within a work slot outlives cancellation
// of its caller. Charge it to the slot as well as the process-wide owner.
tokio::task_local! {
    static ROUND: tokio_util::task::TaskTracker;
}

pub(crate) fn in_round<F: std::future::Future>(
    tracker: tokio_util::task::TaskTracker,
    job: F,
) -> impl std::future::Future<Output = F::Output> {
    ROUND.scope(tracker, job)
}

pub(crate) fn inherit_round<F: std::future::Future>(
    job: F,
) -> impl std::future::Future<Output = F::Output> {
    let owner = ROUND.try_with(Clone::clone).ok();
    let token = owner.as_ref().map(|t| t.token());
    async move {
        let _token = token;
        match owner {
            Some(owner) => in_round(owner, job).await,
            None => job.await,
        }
    }
}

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
        let round = ROUND.try_with(|owner| owner.token()).ok();
        tokio::task::spawn_blocking(move || {
            let _round = round;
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

/// Owns the blocking work of one graph attempt, including jobs whose outer
/// async wait was dropped. The parent closes dispatch before waiting for exit.
#[derive(Clone, Default)]
pub(crate) struct Attempt {
    pub stop: tokio_util::sync::CancellationToken,
    pub jobs: Arc<BlockingTasks>,
}
tokio::task_local! {static ATTEMPT: Attempt;}
impl Attempt {
    pub fn current() -> Option<Self> {
        ATTEMPT.try_with(Clone::clone).ok()
    }
    pub async fn scope<F: std::future::Future>(&self, job: F) -> F::Output {
        ATTEMPT.scope(self.clone(), job).await
    }
}
