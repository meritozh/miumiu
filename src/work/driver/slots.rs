//! A slot owns one root future and all work it started. Resource drains happen
//! inside that slot, so waiting for a child cannot stall another work's turn.
use super::*;
use std::collections::HashMap;
use tokio::task::{Id, JoinError, JoinSet};
use tokio_util::task::TaskTracker;

#[derive(Default)]
struct Slots {
    tasks: JoinSet<anyhow::Result<()>>,
    owners: HashMap<Id, (WorkId, TaskTracker)>,
}
impl Slots {
    fn contains(&self, id: WorkId) -> bool {
        self.owners.values().any(|(work, _)| *work == id)
    }
    fn start(&mut self, driver: Arc<WorkDriver>, id: WorkId) {
        let tracker = TaskTracker::new();
        tracker.close();
        let jobs = tracker.clone();
        let handle = self.tasks.spawn(async move {
            let result =
                crate::runtime::blocking::in_round(jobs.clone(), driver.execute_one(id)).await;
            jobs.wait().await;
            result
        });
        self.owners.insert(handle.id(), (id, tracker));
    }
    async fn finish(
        &mut self,
        driver: &WorkDriver,
        result: Result<(Id, anyhow::Result<()>), JoinError>,
    ) -> anyhow::Result<()> {
        let (task, outcome) = match result {
            Ok(v) => v,
            Err(e) => (e.id(), Err(e.into())),
        };
        let (id, tracker) = self.owners.remove(&task).expect("joined owned work");
        // Only panic or forced abort bypasses the normal worker-side drain.
        tracker.wait().await;
        driver.settle(id)?;
        outcome
    }
    async fn shutdown(&mut self, driver: &WorkDriver) -> anyhow::Result<()> {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        let mut result = Ok(());
        for (_, (id, tracker)) in self.owners.drain() {
            tracker.wait().await;
            if let Err(error) = driver.settle(id) {
                result = Err(error);
            }
        }
        result
    }
}

impl WorkDriver {
    async fn execute_one(self: Arc<Self>, id: WorkId) -> anyhow::Result<()> {
        let owner = self.clone();
        let prepared = self.runtime.blocking(move || Ok(owner.prepare(id))).await?;
        match prepared {
            Ok(Some(start)) => {
                if let Err(error) = self.sessions.run_work(start).await {
                    tracing::warn!(%id,%error,"work execution failed");
                }
            }
            Ok(None) | Err(WorkError::RevisionConflict { .. } | WorkError::StaleExecution) => {}
            Err(error) => {
                let reason = start_failure(&error)?;
                tracing::warn!(%id,%error,"could not start work");
                self.require_recovery(id, reason)?;
            }
        }
        Ok(())
    }

    pub(super) async fn run(self: Arc<Self>) -> anyhow::Result<()> {
        let mut slots = Slots::default();
        let outcome = self.schedule(&mut slots).await;
        self.runtime.close_admission();
        if let Err(error) = &outcome {
            tracing::error!(%error,"work scheduling stopped; closing active leases");
            self.stopping.store(true, Ordering::Release);
            for (id, _) in slots.owners.values() {
                let _ = self.require_recovery(*id, RecoveryReason::AwaitingResume);
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while slots.tasks.join_next().await.is_some() {}
            })
            .await;
        }
        let cleanup = slots.shutdown(&self).await;
        self.runtime.quiesce().await;
        self.sessions.drain_execution_storage().await;
        outcome.and(cleanup)
    }

    async fn schedule(self: &Arc<Self>, slots: &mut Slots) -> anyhow::Result<()> {
        let mut ordinary_turn = false;
        let mut goal_cursor = None;
        let running_since_ms = crate::work::engine::now_ms();
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let stopping = self.stopping.load(Ordering::Acquire);
            if self.force_stop.load(Ordering::Acquire) || stopping && slots.owners.is_empty() {
                return Ok(());
            }
            if !stopping && slots.owners.len() < self.max_active {
                if let Some(work) = self.select(ordinary_turn, slots)? {
                    ordinary_turn = work.answer_priority;
                    slots.start(self.clone(), work.work_id);
                    continue;
                }
            }
            tokio::select! {
                Some(result)=slots.tasks.join_next_with_id(), if !slots.owners.is_empty()=> {slots.finish(self,result).await?;},
                _=self.runtime.wake.notified()=>{},
                _=interval.tick(), if !stopping=>{
                    let driver=self.clone();
                    let after=goal_cursor.take();
                    goal_cursor=self.runtime.blocking(move || {
                        if driver.stopping.load(Ordering::Acquire) {return Ok(None);}
                        Ok(driver.runtime.deliver_due_goals(driver.sessions.default_session().feature_snapshot(), after.as_deref(),running_since_ms)?)
                    }).await?;
                },
            }
        }
    }
    fn select(&self, ordinary_turn: bool, slots: &Slots) -> WorkResult<Option<WorkState>> {
        // Each page is bounded; entries still preparing consume their slot and
        // cannot be selected by the other workers.
        for priority in [!ordinary_turn, ordinary_turn] {
            let mut after = None;
            loop {
                let page = if priority {
                    self.runtime
                        .engine
                        .store
                        .priority_ready(after.as_deref(), 8)?
                } else {
                    self.runtime
                        .engine
                        .store
                        .ordinary_ready(after.as_deref(), 8)?
                };
                if let Some(work) = page
                    .items
                    .into_iter()
                    .find(|w| w.answer_priority == priority && !slots.contains(w.work_id))
                {
                    return Ok(Some(work));
                }
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
        }
        Ok(None)
    }
}
