//! Retries projecting the outcomes of decided attempts into their turns.
//!
//! A decided attempt's outcome reaches its run through a projection: the
//! answer or terminal event into the turn, the status into the run record,
//! the acknowledgement, then the turn closes. One that fails leaves the turn
//! open (a startup walk leaves it open too), and the projection retry is its
//! owner until the turn closes, the close after the acknowledgement
//! included. It holds only what this process handed it, never scans for
//! pending projections: between `ledger.finish` and its acknowledgement a
//! live call's projection is pending too, and is the call's own.
use super::{
    coordinator::AttemptCoordinator,
    ledger::{AttemptKey, TurnWithdrawn},
};
use crate::runtime::run::RunEngine;
use anyhow::{Context, Result};
use std::{collections::BTreeMap, sync::{Arc, Mutex}, time::Duration};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

/// The wait before the first retry in a process; each try that fails
/// doubles it, up to `LONGEST`. With `TRIES`, the last retry of a process
/// that lives through them all comes about 85 minutes after the first
/// failure.
const FIRST: Duration = Duration::from_secs(30);
const LONGEST: Duration = Duration::from_secs(10 * 60);
/// How many tries of a projection may fail before its run is ended without
/// it: the ledger counts them across starts, each start's replay included
/// (`AttemptLedger::projection_failed`).
const TRIES: u32 = 12;

/// The projections handed to the retry, by attempt id, and the signal that
/// one was handed.
#[derive(Default)]
pub(super) struct ProjectionRetry {
    due: Mutex<BTreeMap<String, Retry>>,
    wake: Notify,
}

struct Retry {
    key: AttemptKey,
    at: Instant,
    stage: Stage,
}

/// Where the retry of one projection is.
enum Stage {
    /// Projecting the outcome, after this many tries that failed (as the
    /// ledger last counted them; none known yet when it was handed).
    Projecting { failed: u32 },
    /// Ending the run without its outcome, for this reason, after a try to
    /// do so that failed.
    Abandoning { reason: String },
}

/// The wait after `failed` tries that failed.
fn backoff(failed: u32) -> Duration {
    FIRST.saturating_mul(1 << failed.min(16)).min(LONGEST)
}

impl ProjectionRetry {
    /// Takes the projection of `key`, first tried `FIRST` from now; one
    /// already held keeps its place.
    pub(super) fn hand(&self, key: &AttemptKey) {
        let mut due = self.due.lock().unwrap();
        due.entry(key.attempt_id.clone()).or_insert_with(|| Retry {
            key: key.clone(),
            at: Instant::now() + FIRST,
            stage: Stage::Projecting { failed: 0 },
        });
        drop(due);
        self.wake.notify_one();
    }

    fn take_due(&self, now: Instant) -> Vec<Retry> {
        let mut due = self.due.lock().unwrap();
        let ids: Vec<String> = due.iter().filter(|(_, r)| r.at <= now).map(|(id, _)| id.clone()).collect();
        ids.into_iter().filter_map(|id| due.remove(&id)).collect()
    }

    fn keep(&self, retry: Retry) {
        self.due.lock().unwrap().insert(retry.key.attempt_id.clone(), retry);
    }

    fn next(&self) -> Option<Instant> {
        self.due.lock().unwrap().values().map(|r| r.at).min()
    }
}

impl AttemptCoordinator {
    /// Hands the projection retry the outcome of the decided attempt `key`
    /// while the harness still owes its run that outcome; an attempt whose
    /// projection was acknowledged, that is not decided, or whose round's
    /// owner projects it, stays out. A live call closes its turn before it
    /// acknowledges, so its acknowledged attempt has no turn left to close.
    pub(crate) fn retry_projection(&self, key: &AttemptKey) {
        match self.ledger().owed_projection(key) {
            Ok(None) => {}
            Ok(Some(_)) => self.projections.hand(key),
            // The retry reads it again when it comes due.
            Err(error) => {
                tracing::warn!(attempt_id = %key.attempt_id, %error, "handing a projection to the retry without reading it");
                self.projections.hand(key);
            }
        }
    }

    /// Runs the projection retry until `stop`: a pass whenever a held
    /// projection comes due.
    pub(crate) fn spawn_projection_retry(self: &Arc<Self>, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        let harness = self.clone();
        tokio::spawn(async move {
            loop {
                let next = harness.projections.next();
                let due = async {
                    match next {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = harness.projections.wake.notified() => {}
                    _ = due => harness.retry_projections(Instant::now()).await,
                }
            }
        })
    }

    /// One pass of the projection retry at `now`: tries each held projection
    /// due by then once.
    pub(crate) async fn retry_projections(&self, now: Instant) {
        for retry in self.projections.take_due(now) {
            if let Some(next) = self.retry_once(retry, now).await {
                self.projections.keep(next);
            }
        }
    }

    /// Tries one projection, and returns its next retry while it is still
    /// held. A projection that can never be made, or whose `TRIES`th try
    /// failed, ends its run without the outcome.
    async fn retry_once(&self, retry: Retry, now: Instant) -> Option<Retry> {
        let Retry { key, stage, .. } = retry;
        let reason = match stage {
            Stage::Abandoning { reason } => reason,
            Stage::Projecting { failed } => match self.project_owed(&key).await {
                Ok(()) => return None,
                Err(error) if error.downcast_ref::<TurnWithdrawn>().is_some() => format!("{error:#}"),
                Err(error) => {
                    let failed = self.note_failure(&key, failed);
                    if failed < TRIES {
                        tracing::warn!(attempt_id = %key.attempt_id, failed, error = %format!("{error:#}"), "harness projection failed; retrying");
                        return Some(Retry { key, at: now + backoff(failed), stage: Stage::Projecting { failed } });
                    }
                    format!("{error:#}")
                }
            },
        };
        tracing::warn!(attempt_id = %key.attempt_id, %reason, "harness projection given up; ending its run without it");
        match self.abandon_owed(&key, &reason).await {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(attempt_id = %key.attempt_id, error = %format!("{error:#}"), "could not end the run of an unprojectable attempt; retrying");
                Some(Retry { key, at: now + LONGEST, stage: Stage::Abandoning { reason } })
            }
        }
    }

    /// Notes a failed try of `key`'s projection, `failed` tries having
    /// failed before as far as known, and returns how many have failed. The
    /// ledger counts them across starts while the projection is pending;
    /// once only the turn's close is left, or when the ledger cannot note
    /// it, they count here.
    fn note_failure(&self, key: &AttemptKey, failed: u32) -> u32 {
        match self.ledger().projection_failed(key) {
            Ok(Some(total)) => total,
            Ok(None) => failed + 1,
            Err(error) => {
                tracing::warn!(attempt_id = %key.attempt_id, error = %format!("{error:#}"), "could not note a failed harness projection");
                failed + 1
            }
        }
    }

    /// Projects the outcome of `key` and ends its turn, while its run is the
    /// harness's to end; one already projected only has its turn closed.
    async fn project_owed(&self, key: &AttemptKey) -> Result<()> {
        if self.ledger().decided_for_harness(key)?.is_none() {
            return Ok(());
        }
        self.project_decided(key).await
    }

    /// Ends the run of `key` without its outcome, for `reason`, while the
    /// harness still owes the run that outcome; one whose run already ended
    /// (this ended it, and only the close failed) only has its turn closed.
    async fn abandon_owed(&self, key: &AttemptKey, reason: &str) -> Result<()> {
        let Some(attempt) = self.ledger().owed_projection(key)? else { return self.project_owed(key).await };
        let context = self.context.get().and_then(std::sync::Weak::upgrade).context("context owner unavailable")?;
        self.ledger().abandon_projection(&RunEngine::new(self.store.clone()), &context, &attempt, reason).await
    }
}
