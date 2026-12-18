//! Ports to the task that owns a round of attempts (today: a Work round). The
//! harness owns these interfaces; the owning task implements them, and the
//! composition root hands the implementations in.
use super::ledger::{AttemptLedger, AttemptRecord, AttemptReport};
use crate::work::WorkUsage;
use anyhow::Result;
use miumiu_core::WorkBinding;
use mmdb::{NamespacedStateMutation, StateStore};

/// Checked and recorded in the same commit as an attempt bound to a round.
/// Stateless: reads only the store it is given, so the ledger holds it from
/// construction, before the owning task exists, and its startup recovery can
/// close the round's attempts.
pub(crate) trait RoundGuards: Send + Sync {
    /// A write that commits only while the round still authorizes `run` to
    /// act; refuses when it no longer does (a revision, a control change, a
    /// closed round).
    fn dispatch_guard(&self, state: &StateStore, round: WorkBinding, run: &str) -> Result<NamespacedStateMutation>;
    /// Reserves the round's meter for an attempt whose model calls no
    /// in-process meter counts.
    fn reserve_unmetered(&self, state: &StateStore, round: WorkBinding) -> Result<NamespacedStateMutation>;
    /// Closes a terminal attempt against its round: the writes to commit with
    /// it (the guard, and the usage of an `unmetered` attempt) and whether the
    /// round still takes the attempt's report.
    fn settle(
        &self,
        state: &StateStore,
        round: WorkBinding,
        run: &str,
        report: &AttemptReport,
        unmetered: bool,
    ) -> Result<(Vec<NamespacedStateMutation>, bool)>;
}

/// Asked without a live request: when a handoff measures what a round has
/// spent and when a reconciliation decides one of its attempts. The owner binds
/// it to the coordinator in `restore`, before its rounds start.
#[async_trait::async_trait]
pub(crate) trait Rounds: Send + Sync {
    /// Everything the round has used so far, its graph nodes, checkpoints and
    /// children included.
    fn meter(&self, round: WorkBinding) -> Result<WorkUsage>;
    /// Settles the round from `attempt`, now decided, reading and
    /// acknowledging its projection through `ledger`. The caller ends the
    /// attempt's turn afterwards.
    async fn reconcile(&self, ledger: &AttemptLedger, attempt: &AttemptRecord) -> Result<()>;
}
