//! Ports to the task that owns a round of attempts (today: a Work round). The
//! harness owns these interfaces; the owning task implements them, and the
//! composition root hands the implementations in.
use super::ledger::{AttemptLedger, AttemptRecord, AttemptReport, Spend};
use crate::{
    runtime::execution::{ExecutionHandle, ExecutionInput},
    tools::{pinned_checkout::Checkout, registry::ToolSetSnapshot},
};
use anyhow::Result;
use miumiu_contracts::work::WorkBudget;
use miumiu_core::WorkBinding;
use mmdb::{NamespacedStateMutation, StateStore};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// A round a turn runs as attempts: the owner the harness asks about it, the
/// round's admitted input, and the lease that authorizes its model calls and
/// tells when the round was stopped.
pub(crate) struct Round<'a> {
    pub owner: &'a dyn RoundOwner,
    pub input: &'a ExecutionInput,
    pub lease: ExecutionHandle,
}

/// What an agent call that one of a round's graph nodes makes takes from
/// the round: the lease it runs under, and the owner's standing consent to
/// the round's own shell (O1), which the call holds too. The call routes
/// as its round does, in the round's root with unmetered drivers left out,
/// and its approvals wait as long as the lease may stay active.
#[derive(Clone)]
pub(crate) struct RoundStep {
    pub lease: ExecutionHandle,
    pub standing_shell: bool,
}

/// What a round allows every attempt it runs, fixed when the round was
/// admitted.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RoundLimits {
    /// The round's spend limits; a driver that cannot enforce a set one is
    /// not a candidate.
    pub budget: WorkBudget,
    /// The directory the round authorizes its attempts to work in.
    pub root: Option<PathBuf>,
    /// Why no external driver may run the round, when none may.
    pub external_exclusion: Option<&'static str>,
    /// Whether the round's attempts must change their workspace.
    pub mutation: bool,
    /// Whether the round's grant is the owner's standing consent to its own
    /// project shell, so that shell runs without asking.
    pub standing_shell: bool,
}

/// The report a round's owner made of an attempt's answer. Its shape is the
/// owner's, which encodes and reads the value: the ledger keeps it with the
/// attempt as it was given and hands it back as it was kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct OwnerReport(pub(crate) serde_json::Value);

/// What a round has spent so far, as its owner meters it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RoundMeter {
    /// What the round's settled model calls used, its graph nodes,
    /// checkpoints and children included.
    pub settled: Spend,
    /// Whether one of the round's model calls is still in flight, so
    /// `settled` lacks its tokens.
    pub in_flight: bool,
    /// Whether the round can spend no more under the budget asked about: it
    /// spent that budget, or what it spent is unresolved. The open segment of
    /// the run that asks does not count.
    pub exhausted: bool,
}

/// The task that owns a round, asked while one of the round's attempts runs
/// or settles.
#[async_trait::async_trait]
pub(crate) trait RoundOwner: Send + Sync {
    fn limits(&self) -> &RoundLimits;
    /// The task an external driver gets for this round. The sources that
    /// authorize it are the round input's guard sources.
    async fn disclose(&self) -> Result<String>;
    /// `base` with the round's file source replaced by a read of `root` at
    /// `revision`, the fixed checkout a builtin attempt was admitted on.
    async fn pinned_tools(&self, base: ToolSetSnapshot, root: &Path, revision: &str) -> Result<ToolSetSnapshot>;
    /// The round's report from the answer an external attempt gave over
    /// `checkout`, the checkout the attempt ran on.
    async fn settle_answer(&self, attempt: &str, answer: &str, checkout: &Checkout) -> Result<OwnerReport>;
    /// Hands the round the report of an attempt that settled.
    async fn submit(&self, attempt: &str, report: &OwnerReport) -> Result<()>;
}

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
/// spent, when a restart recovers one of its attempts, and when a
/// reconciliation decides one. The owner binds it to the coordinator in
/// `restore`, before its rounds start.
#[async_trait::async_trait]
pub(crate) trait Rounds: Send + Sync {
    /// What the round has spent so far, and whether it is `exhausted` under
    /// `budget`.
    fn meter(&self, round: WorkBinding, budget: &WorkBudget) -> Result<RoundMeter>;
    /// The owner of the round `attempt` ran for, rebuilt from the round's
    /// durable input, so an answer recovered after a restart settles the way
    /// a live one does.
    fn reopen(self: Arc<Self>, attempt: &AttemptRecord) -> Result<Arc<dyn RoundOwner>>;
    /// Settles the round from `attempt`, now decided, reading and
    /// acknowledging its projection through `ledger`. The caller ends the
    /// attempt's turn afterwards.
    async fn reconcile(&self, ledger: &AttemptLedger, attempt: &AttemptRecord) -> Result<()>;
}
