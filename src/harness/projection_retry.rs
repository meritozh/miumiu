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
//! at a time, so its next message starts only once that turn closes. The
//! owner may also have it tried now, or stop waiting for it
//! (`stop_waiting`), which ends its turn without the outcome when it is
//! already being given up, or when one more try fails.
use super::{
    coordinator::AttemptCoordinator,
    ledger::{AttemptKey, TurnWithdrawn},
};
use crate::runtime::run::RunEngine;
use anyhow::{Context, Result};
use std::{collections::BTreeMap, sync::{Arc, Mutex}, time::Duration};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

/// The wait before the first retry in a process; each try on schedule that
/// fails doubles it, up to `LONGEST`, counted or not (`FailedTries`). With
/// `TRIES`, the last retry of a process that lives through them all comes
/// about 85 minutes after the first failure.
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
    /// Held through each pass, and through whatever else projects a decided
    /// outcome (`pass`), so that two never write one outcome at once.
    pass: tokio::sync::Mutex<()>,
}

struct Retry {
    key: AttemptKey,
    /// When it is tried next: at its schedule's next try, or sooner once
    /// hurried.
    at: Instant,
    /// `at` as the wall clock reads it, set with it (Unix ms).
    at_ms: i64,
    /// Its schedule's next try. A try before it was hurried: one that fails
    /// does not count toward `TRIES` and leaves the schedule as it was.
    scheduled: Instant,
    /// When its last try in this process began, and that as the wall clock
    /// read it (Unix ms).
    tried: Option<(Instant, i64)>,
    /// A try of it is under way. It stays held meanwhile; a hurry meanwhile
    /// asks for the next try at `rerun`, once this one ends.
    in_flight: bool,
    rerun: Option<Instant>,
    /// An input has waited behind its turn in this process: whoever
    /// hurried it read the turn open (the session's queue), or saw an input
    /// waiting in the session when it was handed. Only such a hold is named
    /// as what a session's queue waits for: one whose turn closed before
    /// its acknowledgement holds nothing. It stays set once that input is
    /// withdrawn (by its sender, or by the start, which withdraws what was
    /// queued before it after handing the retry its holds), so whoever
    /// names the hold checks that an input still waits.
    awaited: bool,
    /// How many of its tries on schedule failed.
    failed: FailedTries,
    /// The error its last try failed with.
    error: Option<String>,
    stage: Stage,
}

/// How many tries on schedule of a held projection failed. Each lengthens
/// the wait before the next; only those that leave its outcome owed count
/// toward `TRIES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FailedTries {
    /// Those that count toward `TRIES`: as the ledger last counted them,
    /// across starts, or counted here when it could not note one.
    counted: u32,
    /// Those in this process that did not count: the outcome was saved and
    /// only its turn's close failed, or the ledger could not say whether
    /// the outcome is still owed.
    uncounted: u32,
}

impl FailedTries {
    /// The wait before the next try on schedule.
    fn wait(self) -> Duration {
        backoff(self.counted.saturating_add(self.uncounted))
    }
}

/// Where the retry of one projection is.
#[derive(Clone)]
enum Stage {
    /// Projecting the outcome, or only closing the turn once a try brought
    /// the outcome in and its close failed.
    Projecting,
    /// Ending the run without its outcome, for this reason, after a try to
    /// do so that failed. Only an outcome still owed to its run gets here: a
    /// try that got past the acknowledgement leaves nothing to give up.
    Abandoning { reason: String },
}

/// A held projection whose try is due, as the try reads it.
struct Due {
    key: AttemptKey,
    stage: Stage,
    failed: FailedTries,
    scheduled: Instant,
    /// The try is its schedule's, not a hurried one.
    on_schedule: bool,
}

/// A held projection as the owner's stop reads it.
struct Held {
    failed: FailedTries,
    scheduled: Instant,
    stage: Stage,
}

/// What a try that failed leaves to the next one.
struct Next {
    scheduled: Instant,
    failed: FailedTries,
    stage: Stage,
    error: String,
}

/// What the projection retry holds of a run's outcome once an input has
/// waited behind the run's turn: how far its tries got and what the next
/// one is.
#[derive(Clone, Debug)]
pub(crate) struct HeldProjection {
    pub key: AttemptKey,
    /// How many of its tries failed, as the ledger counted them across
    /// starts; hurried ones do not count.
    pub failed: u32,
    /// How many may fail before its run ends without it.
    pub allowed: u32,
    /// When its next try is due (Unix ms).
    pub next_try_at_ms: i64,
    /// When its last try in this process began (Unix ms).
    pub tried_at_ms: Option<i64>,
    /// It is being given up: its run ends without its outcome at the next
    /// try (the allowed tries failed, or its turn was undone).
    pub abandoning: bool,
    /// The error its last try failed with, as the harness has it.
    pub last_error: Option<String>,
}

/// How the owner's stop of a held projection ended (`stop_waiting`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoppedWaiting {
    /// The try made first brought the outcome into the turn after all.
    Saved,
    /// The turn ended without the outcome.
    GivenUp,
    /// The turn had already closed with the outcome: only the rest of the
    /// projection was left, and nothing was given up.
    AlreadyShown,
}

/// Why a run whose outcome the owner stopped waiting for ended without it;
/// the error the last try failed with follows.
const OWNER_STOPPED: &str = "the owner stopped waiting for it";

/// The wait after `failed` tries that failed.
fn backoff(failed: u32) -> Duration {
    FIRST.saturating_mul(1 << failed.min(16)).min(LONGEST)
}

/// The wall clock's time (Unix ms) at `at`, `now` being this instant.
fn wall_ms(at: Instant, now: Instant) -> i64 {
    let ahead = i64::try_from(at.saturating_duration_since(now).as_millis()).unwrap_or(i64::MAX);
    chrono::Utc::now().timestamp_millis().saturating_add(ahead)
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
            at_ms: wall_ms(now + FIRST, now),
            scheduled: now + FIRST,
            tried: None,
            in_flight: false,
            rerun: None,
            awaited: false,
            failed: FailedTries { counted: failed, uncounted: 0 },
            error: None,
            stage: Stage::Projecting,
        });
        drop(due);
        self.wake.notify_one();
    }

    /// Has the projections held for run `run_id` tried at `now`, or
    /// `HURRY_GAP` after their last try when that is later; one being tried
    /// is tried again then, once that try ends. The caller knows an input
    /// waits behind the run's turn. Returns whether any is held.
    pub(super) fn hurry(&self, run_id: &str, now: Instant) -> bool {
        self.sooner(now, true, |key| key.run_id == run_id)
    }

    /// Has the projection held for exactly `key` tried at `now`, as `hurry`
    /// does, without taking it that an input waits behind its turn
    /// (`AttemptCoordinator::leave_to_retry`). Returns whether it is held.
    fn hurry_held(&self, key: &AttemptKey, now: Instant) -> bool {
        self.sooner(now, false, |held| held == key)
    }

    /// Has the projections held for the keys `matches` takes tried at
    /// `now`, as `hurry` says, noting that an input waits behind their turns
    /// when `awaited`. Returns whether any is held.
    fn sooner(&self, now: Instant, awaited: bool, matches: impl Fn(&AttemptKey) -> bool) -> bool {
        let mut due = self.due.lock().unwrap();
        let mut held = false;
        for retry in due.values_mut().filter(|r| matches(&r.key)) {
            held = true;
            retry.awaited |= awaited;
            let soonest = retry.tried.map_or(now, |(tried, _)| now.max(tried + HURRY_GAP));
            if retry.in_flight {
                retry.rerun = Some(retry.rerun.map_or(soonest, |rerun| rerun.min(soonest)));
            } else if soonest < retry.at {
                retry.at = soonest;
                retry.at_ms = wall_ms(soonest, now);
            }
        }
        drop(due);
        if held {
            self.wake.notify_one();
        }
        held
    }

    /// The projection held for exactly `key`; `None` when none is held for
    /// it.
    fn held(&self, key: &AttemptKey) -> Option<Held> {
        let due = self.due.lock().unwrap();
        due.get(&key.attempt_id).filter(|r| r.key == *key).map(|r| Held { failed: r.failed, scheduled: r.scheduled, stage: r.stage.clone() })
    }

    /// Waits out a pass under way, and keeps the next from starting until
    /// the guard drops: whatever projects a decided outcome beside the retry
    /// holds it.
    pub(super) async fn pass(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.pass.lock().await
    }

    /// The held projections due by `now` and not being tried, now marked as
    /// being tried.
    fn take_due(&self, now: Instant) -> Vec<Due> {
        let mut due = self.due.lock().unwrap();
        let tried_ms = chrono::Utc::now().timestamp_millis();
        due.values_mut()
            .filter(|r| !r.in_flight && r.at <= now)
            .map(|r| {
                r.in_flight = true;
                r.tried = Some((now, tried_ms));
                Due { key: r.key.clone(), stage: r.stage.clone(), failed: r.failed, scheduled: r.scheduled, on_schedule: now >= r.scheduled }
            })
            .collect()
    }

    /// Ends the try of `key` at `now`: the projection is no longer held
    /// without a `next` try, and with one it is tried next at its schedule,
    /// or sooner when hurried during the try.
    fn settle(&self, key: &AttemptKey, next: Option<Next>, now: Instant) {
        let mut due = self.due.lock().unwrap();
        let Some(next) = next else {
            due.remove(&key.attempt_id);
            return;
        };
        if let Some(retry) = due.get_mut(&key.attempt_id) {
            retry.in_flight = false;
            retry.at = retry.rerun.take().map_or(next.scheduled, |rerun| rerun.min(next.scheduled));
            retry.at_ms = wall_ms(retry.at, now);
            retry.scheduled = next.scheduled;
            retry.failed = next.failed;
            retry.stage = next.stage;
            retry.error = Some(next.error);
        }
    }

    fn next(&self) -> Option<Instant> {
        self.due.lock().unwrap().values().filter(|r| !r.in_flight).map(|r| r.at).min()
    }

    /// What is held of run `run_id`'s outcome once an input has waited
    /// behind its turn, a try of it under way or not.
    fn awaited(&self, run_id: &str) -> Option<HeldProjection> {
        let due = self.due.lock().unwrap();
        due.values().find(|r| r.key.run_id == run_id && r.awaited).map(|r| HeldProjection {
            key: r.key.clone(),
            failed: r.failed.counted,
            allowed: TRIES,
            next_try_at_ms: r.at_ms,
            tried_at_ms: r.tried.map(|(_, ms)| ms),
            abandoning: matches!(r.stage, Stage::Abandoning { .. }),
            last_error: r.error.clone(),
        })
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

    /// Has the projection retry try the outcome of exactly `key` at `now`, as
    /// `hurry_projection` does, when it holds it: the owner asks for it.
    /// Returns whether it holds it.
    pub(crate) fn hurry_held_projection(&self, key: &AttemptKey, now: Instant) -> bool {
        self.projections.held(key).is_some() && self.projections.hurry(&key.run_id, now)
    }

    /// The owner stops waiting for the outcome of exactly `key`, which the
    /// projection retry holds; `None` when it holds none for `key`. Its turn
    /// had already closed with the outcome: what is left of the projection
    /// is finished, and nothing is given up. A run the retry is already
    /// giving up is given up, for the reason it was being given up for,
    /// without trying the outcome again. Otherwise the outcome is tried once
    /// more (a try that does not count): one that brings the outcome in is
    /// kept, its turn's close tried again if that failed; only one that
    /// fails before that ends the run without it, failed, for "the owner
    /// stopped waiting for it" and the error that try failed with as `shown`
    /// words an error for the owner. It waits for a pass under way and runs
    /// before the next. A run it cannot end, or a turn it cannot close, the
    /// retry takes up again at its next try. A read that fails before it
    /// gets that far (the attempt, its turn, or whether the outcome is still
    /// owed once the try failed) leaves the hold as it was, its schedule
    /// included. Either way the error reaches the caller.
    pub(crate) async fn stop_waiting(&self, key: &AttemptKey, shown: impl Fn(&str) -> String) -> Result<Option<StoppedWaiting>> {
        let _pass = self.projections.pass().await;
        let Some(held) = self.projections.held(key) else { return Ok(None) };
        if self.turn_closed(key).await? {
            self.end_held(key, OWNER_STOPPED, held.failed).await?;
            return Ok(Some(StoppedWaiting::AlreadyShown));
        }
        let reason = match &held.stage {
            Stage::Abandoning { reason } => reason.clone(),
            Stage::Projecting => {
                let Err(error) = self.project_owed(key).await else {
                    self.projections.settle(key, None, Instant::now());
                    return Ok(Some(StoppedWaiting::Saved));
                };
                if self.ledger().owed_projection(key)?.is_none() {
                    tracing::warn!(attempt_id = %key.attempt_id, error = %format!("{error:#}"), "a saved outcome's turn did not close; closing it again");
                    self.close_held(key, &held).await?;
                    return Ok(Some(StoppedWaiting::Saved));
                }
                format!("{OWNER_STOPPED} (last error: {})", shown(&format!("{error:#}")))
            }
        };
        Ok(Some(if self.end_held(key, &reason, held.failed).await? { StoppedWaiting::GivenUp } else { StoppedWaiting::AlreadyShown }))
    }

    /// Whether the turn of `key`'s run has closed.
    async fn turn_closed(&self, key: &AttemptKey) -> Result<bool> {
        let attempt = self.ledger().attempt(key)?.context("attempt missing")?;
        let context = self.context.get().and_then(std::sync::Weak::upgrade).context("context owner unavailable")?;
        Ok(matches!(context.turn_state(&attempt.session_id, &key.run_id).await?, Some(mmdb::context::TurnState::Closed(_))))
    }

    /// Ends the run of the held `key` without its outcome, for `reason`
    /// (`abandon_owed`), and lets the retry go of it; `failed` of its tries
    /// failed. One it cannot end it goes on ending at its next try,
    /// `LONGEST` from now. Returns whether the run was given up.
    async fn end_held(&self, key: &AttemptKey, reason: &str, failed: FailedTries) -> Result<bool> {
        let ended = self.abandon_owed(key, reason).await;
        let now = Instant::now();
        let next = ended.as_ref().err().map(|error| Next {
            scheduled: now + LONGEST,
            failed,
            stage: Stage::Abandoning { reason: reason.to_owned() },
            error: format!("{error:#}"),
        });
        self.projections.settle(key, next, now);
        ended
    }

    /// Closes the turn of the held `key`, whose outcome its run already
    /// has, and lets the retry go of it. One it cannot close it goes on
    /// closing at its next try, the schedule as it was.
    async fn close_held(&self, key: &AttemptKey, held: &Held) -> Result<()> {
        let closed = self.project_owed(key).await;
        let next = closed.as_ref().err().map(|error| Next {
            scheduled: held.scheduled,
            failed: held.failed,
            stage: Stage::Projecting,
            error: format!("{error:#}"),
        });
        self.projections.settle(key, next, Instant::now());
        closed
    }

    /// Leaves the decided outcome of `key` to the projection retry when the
    /// retry holds it and projects it, the harness's to project: has the
    /// retry try it now, at the stage it is at, and returns true. One the
    /// retry does not hold, or holds without projecting it (a round's,
    /// whose owner projects it; the retry lets it go at its first try), is
    /// left to the caller. Whatever would project a decided outcome beside
    /// the retry asks this first, under the pass lock
    /// (`project_reconciliation`), so a run being given up is not shown
    /// beside the retry, with nothing left owed.
    pub(super) fn leave_to_retry(&self, key: &AttemptKey, now: Instant) -> Result<bool> {
        if self.projections.held(key).is_none() || self.ledger().decided_for_harness(key)?.is_none() {
            return Ok(false);
        }
        Ok(self.projections.hurry_held(key, now))
    }

    /// What the projection retry holds of run `run_id`'s outcome once an
    /// input has waited behind the run's turn; `None` when it holds none,
    /// or no input has waited behind it. The input may be gone since: the
    /// caller checks that one still waits.
    pub(crate) fn awaited_projection(&self, run_id: &str) -> Option<HeldProjection> {
        self.projections.awaited(run_id)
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
        let _pass = self.projections.pass().await;
        for due in self.projections.take_due(now) {
            let next = self.retry_once(&due, now).await;
            self.projections.settle(&due.key, next, now);
        }
    }

    /// Tries one projection, and returns what its next try needs while it is
    /// still held. A projection that can never be made, or whose `TRIES`th
    /// counted try failed, ends its run without the outcome, unless its turn
    /// already closed with it (`abandon_owed`). Only a try on schedule that
    /// leaves the outcome owed counts (`count_failure`): one whose try got
    /// past the acknowledgement keeps its outcome, and only its turn's close
    /// is tried again, so it never reads as more tries failing than are
    /// allowed; nor does one whose ledger cannot be read. Each try on
    /// schedule that fails still doubles the wait, so a close or a ledger
    /// that keeps failing is tried no more often than any other. A hurried
    /// try that fails counts for nothing and leaves the schedule as it was.
    async fn retry_once(&self, due: &Due, now: Instant) -> Option<Next> {
        let key = &due.key;
        let (failed, reason) = match &due.stage {
            Stage::Abandoning { reason } => (due.failed, reason.clone()),
            Stage::Projecting => match self.project_owed(key).await {
                Ok(()) => return None,
                Err(error) if error.downcast_ref::<TurnWithdrawn>().is_some() => (due.failed, format!("{error:#}")),
                Err(error) if !due.on_schedule => {
                    let error = format!("{error:#}");
                    tracing::warn!(attempt_id = %key.attempt_id, %error, "hurried harness projection failed; retrying on schedule");
                    return Some(Next { scheduled: due.scheduled, failed: due.failed, stage: Stage::Projecting, error });
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    let Some(counted) = self.count_failure(key, due.failed.counted, &error) else {
                        let failed = FailedTries { uncounted: due.failed.uncounted.saturating_add(1), ..due.failed };
                        return Some(Next { scheduled: now + failed.wait(), failed, stage: Stage::Projecting, error });
                    };
                    let failed = FailedTries { counted, ..due.failed };
                    if counted < TRIES {
                        tracing::warn!(attempt_id = %key.attempt_id, failed = counted, %error, "harness projection failed; retrying");
                        return Some(Next { scheduled: now + failed.wait(), failed, stage: Stage::Projecting, error });
                    }
                    (failed, error)
                }
            },
        };
        tracing::warn!(attempt_id = %key.attempt_id, %reason, "harness projection given up; ending its run without it");
        match self.abandon_owed(key, &reason).await {
            Ok(true) => None,
            Ok(false) => {
                tracing::info!(attempt_id = %key.attempt_id, "its turn had closed with the outcome; its run keeps it");
                None
            }
            Err(error) => {
                let error = format!("{error:#}");
                tracing::warn!(attempt_id = %key.attempt_id, %error, "could not end the run of an unprojectable attempt; retrying");
                let scheduled = if due.on_schedule { now + LONGEST } else { due.scheduled };
                Some(Next { scheduled, failed, stage: Stage::Abandoning { reason }, error })
            }
        }
    }

    /// Counts toward `TRIES` the try on schedule of `key`'s projection that
    /// failed with `error`, `failed` counted ones having failed before, and
    /// returns how many counted ones have failed now. `None`, with the
    /// reason in the log, when it does not count: the try got past the
    /// acknowledgement and only the turn's close failed, or the ledger
    /// cannot say whether the outcome is still owed (nothing is given up
    /// then).
    fn count_failure(&self, key: &AttemptKey, failed: u32, error: &str) -> Option<u32> {
        match self.ledger().owed_projection(key) {
            Ok(Some(_)) => Some(self.note_failure(key, failed)),
            Ok(None) => {
                tracing::warn!(attempt_id = %key.attempt_id, %error, "a saved outcome's turn did not close; retrying");
                None
            }
            Err(unread) => {
                let unread = format!("{unread:#}");
                tracing::warn!(attempt_id = %key.attempt_id, %error, %unread, "harness projection failed, and whether its outcome is still owed could not be read; retrying");
                None
            }
        }
    }

    /// Notes a failed try of `key`'s projection, still owed, `failed` tries
    /// having failed before as far as known, and returns how many have
    /// failed. The ledger counts them across starts while the projection is
    /// pending; when it cannot note one, it counts here, and one no longer
    /// pending by then is not counted.
    fn note_failure(&self, key: &AttemptKey, failed: u32) -> u32 {
        match self.ledger().projection_failed(key) {
            Ok(Some(total)) => total,
            Ok(None) => failed,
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
    /// Nothing else comes here with nothing owed: a try to project that got
    /// past the acknowledgement leaves its outcome to its run, and only the
    /// close to try again (`retry_once`, `stop_waiting`). Returns whether the
    /// run was given up: not one whose turn had already closed with the
    /// outcome, whose run keeps it (`abandon_projection`).
    async fn abandon_owed(&self, key: &AttemptKey, reason: &str) -> Result<bool> {
        let Some(attempt) = self.ledger().owed_projection(key)? else { return self.project_owed(key).await.map(|()| true) };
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
    /// for meanwhile, it is still named as what an input waits for, and a
    /// hurry meanwhile finds it and asks for another try once this one ends,
    /// `HURRY_GAP` after it began. That try comes before the schedule's, so
    /// it is a hurried one. Only a hurried hold is named at all: until an
    /// input waits behind its turn, nothing reads it as holding one.
    #[tokio::test]
    async fn a_projection_being_tried_stays_held_and_takes_a_hurry() {
        let retry = ProjectionRetry::default();
        let now = Instant::now();
        retry.hand(&key(), 3, now);
        assert!(retry.awaited("run").is_none(), "no input waits behind it yet");
        let due = retry.take_due(now + FIRST);
        assert_eq!((due.len(), due[0].failed), (1, FailedTries { counted: 3, uncounted: 0 }));
        assert!(due[0].on_schedule);
        assert!(retry.take_due(now + FIRST).is_empty(), "a try under way is not taken again");
        assert_eq!(retry.next(), None, "nor waited for");
        assert!(retry.hurry("run", now + FIRST + Duration::from_secs(1)), "it stays held while it is tried");
        let held = retry.awaited("run").expect("named while it is tried");
        assert_eq!((held.key, held.failed, held.allowed, held.abandoning), (key(), 3, TRIES, false));
        assert!(held.tried_at_ms.is_some() && held.last_error.is_none());

        let scheduled = now + FIRST + backoff(4);
        let failed = |error: &str| Some(Next { scheduled, failed: FailedTries { counted: 4, uncounted: 0 }, stage: Stage::Projecting, error: error.into() });
        retry.settle(&key(), failed("the store is busy"), now + FIRST);
        assert_eq!(retry.next(), Some(now + FIRST + HURRY_GAP), "the hurry asked for another try");
        let held = retry.awaited("run").unwrap();
        assert_eq!((held.failed, held.last_error.as_deref()), (4, Some("the store is busy")));
        let due = retry.take_due(now + FIRST + HURRY_GAP);
        assert!(!due[0].on_schedule, "before the schedule's try");
        retry.settle(&key(), failed("still busy"), now + FIRST + HURRY_GAP);
        assert_eq!(retry.next(), Some(scheduled), "then the schedule's");
        assert_eq!(retry.awaited("run").unwrap().last_error.as_deref(), Some("still busy"));
        retry.settle(&key(), None, scheduled);
        assert!(!retry.hurry("run", scheduled), "projected, it is no longer held");
        assert!(retry.awaited("run").is_none());
    }
}
