//! The one interface every harness runs an attempt through. The coordinator
//! routes, packages, dispatches and recovers an attempt by the traits its
//! driver declares; it never asks which driver it holds.
use super::{
    coordinator::TurnRequest,
    disclosure::Package,
    ledger::{AttemptKey, AttemptPhase, AttemptRecord, AttemptReport},
    HarnessProfile, ModelBinding, RoutingDecision,
};
use anyhow::{ensure, Result};
use miumiu_contracts::harness::NativeBinding;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// What a driver is, as far as routing, dispatch and recovery depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DriverTraits {
    /// Runs inside the daemon and writes the turn's history as it goes. An
    /// attempt it failed while still dispatching had no effect; a restart
    /// leaves nothing of it running.
    pub in_process: bool,
    /// Can tell after a restart what became of an attempt it accepted.
    pub observable: bool,
    /// Every model call it makes passes the daemon's meter, so it can keep a
    /// hard token or call budget.
    pub meters_model_calls: bool,
    /// What it is given of the turn.
    pub input: DriverInputKind,
    /// What it needs of the turn's workspace.
    pub workspace: WorkspaceNeed,
    /// Can continue the native thread the session's last attempt left.
    pub resumes_native_thread: bool,
}

impl DriverTraits {
    /// Whether the driver may run only under a read-only grant: the host
    /// cannot gate the writes of a process it does not run, and a pinned
    /// checkout is only read.
    pub(crate) fn needs_read_only(&self) -> bool {
        !self.in_process || self.workspace == WorkspaceNeed::PinnedCheckout
    }

    /// Refuses traits that disagree on where the driver runs. An in-process
    /// driver writes the turn's history as it goes, which only the session
    /// window lets it do, and no driver outside the daemon can be handed the
    /// session's agent; only the disclosed text carries a native thread to
    /// continue; and no daemon meter sees the model calls of a process
    /// outside it. The coordinator hands a driver its input by `input` but
    /// tells by `in_process` whether a failed dispatch had an effect and
    /// whether a restart left the attempt running, so traits that disagree
    /// would misjudge either without a word.
    fn check(&self, id: &str) -> Result<()> {
        ensure!(
            self.in_process == (self.input == DriverInputKind::SessionWindow),
            "harness driver {id} must read the session window exactly when it runs in the daemon"
        );
        ensure!(
            !(self.in_process && self.resumes_native_thread),
            "harness driver {id} runs in the daemon, so it has no native thread to resume"
        );
        ensure!(
            self.in_process || !self.meters_model_calls,
            "harness driver {id} runs outside the daemon, so no daemon meter sees its model calls"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriverInputKind {
    /// The session itself: its history, the host's tools and the caller's
    /// prefixes.
    SessionWindow,
    /// Only a package of text the host disclosed, under the sources that
    /// authorize it.
    DisclosedText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceNeed {
    /// Runs with or without one.
    Optional,
    /// Only reads a fixed Git commit of an explicit workspace, so it never
    /// writes.
    PinnedCheckout,
}

/// The candidate routing asks a driver about.
pub(crate) struct ProbeTarget<'a> {
    pub profile: Option<&'a HarnessProfile>,
    pub workspace: Option<&'a Path>,
    pub is_work: bool,
    pub read_only: bool,
    pub approve_writes: bool,
    /// The commit of `workspace` the host pinned for a read-only review.
    pub pinned_checkout: Option<&'a str>,
}

/// A driver's answer to a probe: what the candidate records of it, whether
/// or not the driver is available.
pub(crate) struct Probe {
    pub available: bool,
    pub reason: Option<String>,
    pub version: String,
    pub profile_rev: String,
    pub checkout_rev: Option<String>,
    /// The daemon model the attempt would call, for a driver that calls one.
    pub model: Option<ModelBinding>,
}

/// One committed attempt, as its driver is asked to run it. The host keeps
/// no other sender of `events`: once the driver returns and drops it, the
/// host has taken in everything the driver reported.
pub(crate) struct DriverTurn<'a> {
    pub key: &'a AttemptKey,
    pub decision: &'a RoutingDecision,
    pub input: DriverInput<'a>,
    /// Cancelled once the host wants the attempt stopped, or once the
    /// disclosure a driver was given lost its authority. The host checks on
    /// every ledger notification and every 100 ms.
    pub stop: CancellationToken,
    /// Where the driver reports what it does while it runs.
    pub events: mpsc::Sender<DriverEvent>,
}

/// What a driver is given of the turn, by its `input` trait.
pub(crate) enum DriverInput<'a> {
    /// The caller's session. `stop_requested` asks the host now whether it
    /// wants the attempt stopped (it may record the stop): `stop` is only
    /// cancelled at the host's next check, so an in-daemon driver asks once
    /// more right before its model may act.
    Local {
        request: &'a TurnRequest<'a>,
        stop_requested: &'a (dyn Fn() -> Result<bool> + Send + Sync),
    },
    /// The disclosed package and the native thread to continue.
    Disclosed {
        package: &'a Package,
        resume: Option<NativeBinding>,
    },
}

/// What a driver reports while its attempt runs, for the host to take in
/// before the attempt ends.
pub(crate) enum DriverEvent {
    /// The native turn the attempt runs as.
    Accepted { binding: NativeBinding },
    /// The answer's text so far, for the turn's live preview.
    Draft { text: String },
    /// The tokens the attempt used so far.
    Usage { input_tokens: u64, output_tokens: u64 },
    /// A page of the pinned checkout the driver is about to read. The host
    /// commits it as the attempt's evidence and only then answers `ack`, so
    /// the driver never reads a page the host did not keep.
    Evidence {
        path: String,
        commit: String,
        blob: String,
        offset: u64,
        text: String,
        ack: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
    },
}

/// How an attempt ended, as its driver tells it.
#[derive(Debug, Clone)]
pub(crate) enum DriverOutcome {
    /// Wrote its turn into history while it ran; the attempt ends as reported.
    Finished { phase: AttemptPhase, report: AttemptReport },
    /// A final answer for the host to persist and project, bound to the
    /// native turn that gave it.
    Answered { text: String, binding: NativeBinding },
    NotStarted { reason: String },
    Failed { reason: String },
    Cancelled,
    NeedsReconciliation { reason: String },
}

#[async_trait::async_trait]
pub(crate) trait HarnessDriver: Send + Sync {
    fn id(&self) -> &str;
    fn traits(&self) -> &DriverTraits;
    /// Whether the driver can run `target`, and what its candidate records.
    /// Asked on every routing decision, so it starts no attempt, and starts
    /// a process only to check an executable it holds no current answer
    /// from: one it has not seen, or one whose process then failed to start
    /// an attempt.
    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe;
    /// Runs one committed attempt; returns only after any process it owns has
    /// stopped. An error is a dispatch failure: the host tells from the
    /// attempt's phase and `in_process` whether it could have had an effect.
    async fn run(&self, turn: DriverTurn<'_>) -> Result<DriverOutcome>;
    /// After a restart: what became of an attempt the previous process
    /// accepted, or `None` when that can no longer be told. Asked only of an
    /// `observable` driver.
    async fn observe(&self, attempt: &AttemptRecord) -> Option<DriverOutcome>;
}

/// The drivers this daemon was built with. Each id is reserved for its
/// driver whether or not it is enabled; a disabled driver is never routed
/// to.
pub(crate) struct Drivers {
    builtin: Arc<dyn HarnessDriver>,
    enabled: BTreeMap<String, Arc<dyn HarnessDriver>>,
    reserved: BTreeSet<String>,
}

impl Drivers {
    /// `builtin` runs every custom profile and cannot be disabled; any of
    /// `others` named in `disabled` is. Refuses a driver, enabled or not,
    /// whose traits disagree.
    pub(crate) fn new(
        builtin: Arc<dyn HarnessDriver>,
        others: impl IntoIterator<Item = Arc<dyn HarnessDriver>>,
        disabled: &[String],
    ) -> Result<Self> {
        builtin.traits().check(builtin.id())?;
        let mut reserved = BTreeSet::from([builtin.id().to_owned()]);
        let mut enabled = BTreeMap::new();
        for driver in others {
            let id = driver.id().to_owned();
            driver.traits().check(&id)?;
            ensure!(reserved.insert(id.clone()), "two harness drivers share the id {id}");
            if !disabled.contains(&id) {
                enabled.insert(id, driver);
            }
        }
        Ok(Self { builtin, enabled, reserved })
    }

    /// Whether `id` names a driver, enabled or not: no custom profile may
    /// take it.
    pub(crate) fn reserves(&self, id: &str) -> bool {
        self.reserved.contains(id)
    }

    /// The ids of the drivers routing weighs, the builtin first.
    pub(crate) fn routed(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.builtin.id()).chain(self.enabled.keys().map(String::as_str))
    }

    /// Whether routing weighs the driver `id`.
    pub(crate) fn routes(&self, id: &str) -> bool {
        id == self.builtin.id() || self.enabled.contains_key(id)
    }

    /// The driver that runs profile `id`: the enabled driver of that id, or
    /// else the builtin, which every custom profile configures. A disabled
    /// driver's id resolves to the builtin too, so an attempt it ran is not
    /// observed while it stays disabled.
    pub(crate) fn for_profile(&self, id: &str) -> &dyn HarnessDriver {
        self.enabled.get(id).unwrap_or(&self.builtin).as_ref()
    }
}
