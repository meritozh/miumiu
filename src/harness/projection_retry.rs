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
//!
//! A held projection is tried on a schedule that backs off, and sooner when
//! an input waits behind its turn (`hurry`): a session holds one open turn
//! at a time, so its next message starts only once that turn closes.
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
/// (`AttemptLedger::projection_failed`). Hurried tries do not count.
const TRIES: u32 = 12;
/// The least time between two tries of one projection when hurried: inputs
/// that wait behind its turn hurry it each time their queue changes.
const HURRY_GAP: Duration = Duration::from_secs(5);

/// The projections handed to the retry, by attempt id, and the signal that
/// one was handed or hurried.
#[derive(Default)]
pub(super) struct ProjectionRetry {
    due: Mutex<BTreeMap<String, Retry>>,
    wake: Notify,
}

struct Retry {
    key: AttemptKey,
    /// When it is tried next: at its schedule's next try, or sooner once
    /// hurried.
    at: Instant,
    /// Its schedule's next try. A try before it was hurried: one that fails
    /// does not count toward `TRIES` and leaves the schedule as it was.
    scheduled: Instant,
    /// When its last try in this process began.
    tried: Option<Instant>,
    /// A try of it is under way. It stays held meanwhile; a hurry meanwhile
    /// asks for the next try at `rerun`, once this one ends.
    in_flight: bool,
    rerun: Option<Instant>,
    stage: Stage,
}

/// Where the retry of one projection is.
#[derive(Clone)]
enum Stage {
    /// Projecting the outcome, after this many tries that failed (as the
    /// ledger last counted them).
    Projecting { failed: u32 },
    /// Ending the run without its outcome, for this reason, after a try to
    /// do so that failed.
    Abandoning { reason: String },
}

/// A held projection whose try is due, as the try reads it.
struct Due {
    key: AttemptKey,
    stage: Stage,
    scheduled: Instant,
    /// The try is its schedule's, not a hurried one.
    on_schedule: bool,
}

/// What a try that failed leaves to the next one.
struct Next {
    scheduled: Instant,
    stage: Stage,
}

/// The wait after `failed` tries that failed.
fn backoff(failed: u32) -> Duration {
    FIRST.saturating_mul(1 << failed.min(16)).min(LONGEST)
}

impl ProjectionRetry {
    /// Takes the projection of `key`, `failed` of its tries having failed so
    /// far, first tried `FIRST` after `now`; one already held keeps its
    /// place.
    pub(super) fn hand(&self, key: &AttemptKey, failed: u32, now: Instant) {
        let mut due = self.due.lock().unwrap();
        due.entry(key.attempt_id.clone()).or_insert_with(|| Retry {
            key: key.clone(),
            at: now + FIRST,
            scheduled: now + FIRST,
            tried: None,
            in_flight: false,
            rerun: None,
            stage: Stage::Projecting { failed },
        });
        drop(due);
        self.wake.notify_one();
    }

    /// Has the projections held for run `run_id` tried at `now`, or
    /// `HURRY_GAP` after their last try when that is later; one being tried
    /// is tried again then, once that try ends. Returns whether any is
    /// held.
    pub(super) fn hurry(&self, run_id: &str, now: Instant) -> bool {
        let mut due = self.due.lock().unwrap();
        let mut held = false;
        for retry in due.values_mut().filter(|r| r.key.run_id == run_id) {
            held = true;
            let soonest = retry.tried.map_or(now, |tried| now.max(tried + HURRY_GAP));
            if retry.in_flight {
                retry.rerun = Some(retry.rerun.map_or(soonest, |rerun| rerun.min(soonest)));
            } else {
                retry.at = retry.at.min(soonest);
            }
        }
        drop(due);
        if held {
            self.wake.notify_one();
        }
        held
    }

    /// The held projections due by `now` and not being tried, now marked as
    /// being tried.
    fn take_due(&self, now: Instant) -> Vec<Due> {
        let mut due = self.due.lock().unwrap();
        due.values_mut()
            .filter(|r| !r.in_flight && r.at <= now)
            .map(|r| {
                r.in_flight = true;
                r.tried = Some(now);
                Due { key: r.key.clone(), stage: r.stage.clone(), scheduled: r.scheduled, on_schedule: now >= r.scheduled }
            })
            .collect()
    }

    /// Ends the try of `key`: the projection is no longer held without a
    /// `next` try, and with one it is tried next at its schedule, or sooner
    /// when hurried during the try.
    fn settle(&self, key: &AttemptKey, next: Option<Next>) {
        let mut due = self.due.lock().unwrap();
        let Some(next) = next else {
            due.remove(&key.attempt_id);
            return;
        };
        if let Some(retry) = due.get_mut(&key.attempt_id) {
            retry.in_flight = false;
            retry.at = retry.rerun.take().map_or(next.scheduled, |rerun| rerun.min(next.scheduled));
            retry.scheduled = next.scheduled;
            retry.stage = next.stage;
        }
    }

    fn next(&self) -> Option<Instant> {
        self.due.lock().unwrap().values().filter(|r| !r.in_flight).map(|r| r.at).min()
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
            Ok(Some(attempt)) => self.hold_projection(key, Some(&attempt.session_id)),
            // The retry reads it again when it comes due.
            Err(error) => {
                tracing::warn!(attempt_id = %key.attempt_id, %error, "handing a projection to the retry without reading it");
                self.hold_projection(key, None);
            }
        }
    }

    /// Hands the retry the projection of `key`, whose attempt ran in
    /// `session` when that could be read, counting on from the tries of it
    /// the ledger counted. Its first try comes at once while an input waits
    /// in that session to start a turn: the session's queue hurries the hold
    /// it finds when its input starts to wait (`hurry_projection`), and this
    /// covers a hold that begins after that (a reconciliation whose
    /// projection failed, say).
    pub(super) fn hold_projection(&self, key: &AttemptKey, session: Option<&str>) {
        let failed = self.ledger().projection_failures(key).unwrap_or_else(|error| {
            tracing::warn!(attempt_id = %key.attempt_id, error = %format!("{error:#}"), "could not read a projection's failed tries");
            None
        });
        let now = Instant::now();
        self.projections.hand(key, failed.unwrap_or(0), now);
        if session.is_some_and(|session| self.input_waits_in(session)) {
            self.projections.hurry(&key.run_id, now);
        }
    }

    /// Whether an input waits in `session`'s queue to start a turn.
    fn input_waits_in(&self, session: &str) -> bool {
        super::inbox::waiting(self.store.state(), session).map_or_else(
            |error| {
                tracing::warn!(session, error = %format!("{error:#}"), "could not read a session's queue for the projection retry");
                false
            },
            |waiting| !waiting.is_empty(),
        )
    }

    /// Has the outcome of run `run_id`, which the projection retry holds,
    /// tried at `now`: an input waits behind its turn. Tries come at most
    /// `HURRY_GAP` apart, and do not count toward the tries the retry
    /// allows. Returns whether the retry holds any for the run.
    pub(crate) fn hurry_projection(&self, run_id: &str, now: Instant) -> bool {
        self.projections.hurry(run_id, now)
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
        for due in self.projections.take_due(now) {
            let next = self.retry_once(&due, now).await;
            self.projections.settle(&due.key, next);
        }
    }

    /// Tries one projection, and returns what its next try needs while it is
    /// still held. A projection that can never be made, or whose `TRIES`th
    /// try on schedule failed, ends its run without the outcome. A hurried
    /// try that fails counts for nothing and leaves the schedule as it was.
    async fn retry_once(&self, due: &Due, now: Instant) -> Option<Next> {
        let key = &due.key;
        let reason = match &due.stage {
            Stage::Abandoning { reason } => reason.clone(),
            Stage::Projecting { failed } => match self.project_owed(key).await {
                Ok(()) => return None,
                Err(error) if error.downcast_ref::<TurnWithdrawn>().is_some() => format!("{error:#}"),
                Err(error) if !due.on_schedule => {
                    tracing::warn!(attempt_id = %key.attempt_id, error = %format!("{error:#}"), "hurried harness projection failed; retrying on schedule");
                    return Some(Next { scheduled: due.scheduled, stage: due.stage.clone() });
                }
                Err(error) => {
                    let failed = self.note_failure(key, *failed);
                    if failed < TRIES {
                        tracing::warn!(attempt_id = %key.attempt_id, failed, error = %format!("{error:#}"), "harness projection failed; retrying");
                        return Some(Next { scheduled: now + backoff(failed), stage: Stage::Projecting { failed } });
                    }
                    format!("{error:#}")
                }
            },
        };
        tracing::warn!(attempt_id = %key.attempt_id, %reason, "harness projection given up; ending its run without it");
        match self.abandon_owed(key, &reason).await {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(attempt_id = %key.attempt_id, error = %format!("{error:#}"), "could not end the run of an unprojectable attempt; retrying");
                let scheduled = if due.on_schedule { now + LONGEST } else { due.scheduled };
                Some(Next { scheduled, stage: Stage::Abandoning { reason } })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> AttemptKey {
        AttemptKey { run_id: "run".into(), attempt_id: "attempt".into(), fence: 1 }
    }

    /// A projection being tried stays held: it is not taken twice or waited
    /// for meanwhile, and a hurry meanwhile finds it and asks for another
    /// try once this one ends, `HURRY_GAP` after it began. That try comes
    /// before the schedule's, so it is a hurried one.
    #[tokio::test]
    async fn a_projection_being_tried_stays_held_and_takes_a_hurry() {
        let retry = ProjectionRetry::default();
        let now = Instant::now();
        retry.hand(&key(), 3, now);
        let due = retry.take_due(now + FIRST);
        assert_eq!(due.len(), 1);
        assert!(due[0].on_schedule);
        assert!(retry.take_due(now + FIRST).is_empty(), "a try under way is not taken again");
        assert_eq!(retry.next(), None, "nor waited for");
        assert!(retry.hurry("run", now + FIRST + Duration::from_secs(1)), "it stays held while it is tried");

        let scheduled = now + FIRST + backoff(4);
        retry.settle(&key(), Some(Next { scheduled, stage: Stage::Projecting { failed: 4 } }));
        assert_eq!(retry.next(), Some(now + FIRST + HURRY_GAP), "the hurry asked for another try");
        let due = retry.take_due(now + FIRST + HURRY_GAP);
        assert!(!due[0].on_schedule, "before the schedule's try");
        retry.settle(&key(), Some(Next { scheduled, stage: Stage::Projecting { failed: 4 } }));
        assert_eq!(retry.next(), Some(scheduled), "then the schedule's");
        retry.settle(&key(), None);
        assert!(!retry.hurry("run", scheduled), "projected, it is no longer held");
    }
}
