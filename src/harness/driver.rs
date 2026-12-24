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
use miumiu_contracts::{
    harness::NativeBinding,
    permission::{EffectiveMode, RequestKind},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) use miumiu_contracts::harness::{DriverInputKind, DriverModes, DriverTraits, WorkspaceNeed};

/// Refuses traits that disagree on where the driver runs. An in-process
/// driver writes the turn's history as it goes, which only the session
/// window lets it do, and no driver outside the daemon can be handed the
/// session's agent; only the disclosed text carries a native thread to
/// continue; and no daemon meter sees the model calls of a process outside
/// it. The coordinator hands a driver its input by `input` but tells by
/// `in_process` whether a failed dispatch had an effect and whether a
/// restart left the attempt running, so traits that disagree would misjudge
/// either without a word. A driver that reads a pinned checkout never
/// writes, so it runs only in plan. A driver outside the daemon that runs
/// other modes asks the host for what its mode does not allow by itself
/// (`DriverEvent::Approval`).
fn check(id: &str, traits: &DriverTraits) -> Result<()> {
    ensure!(
        traits.in_process == (traits.input == DriverInputKind::SessionWindow),
        "harness driver {id} must read the session window exactly when it runs in the daemon"
    );
    ensure!(
        !(traits.in_process && traits.resumes_native_thread),
        "harness driver {id} runs in the daemon, so it has no native thread to resume"
    );
    ensure!(
        traits.in_process || !traits.meters_model_calls,
        "harness driver {id} runs outside the daemon, so no daemon meter sees its model calls"
    );
    ensure!(
        traits.workspace != WorkspaceNeed::PinnedCheckout || traits.modes == DriverModes::PlanOnly,
        "harness driver {id} reads a pinned checkout, so it runs only in plan"
    );
    Ok(())
}

/// The candidate routing asks a driver about.
pub(crate) struct ProbeTarget<'a> {
    pub profile: Option<&'a HarnessProfile>,
    pub workspace: Option<&'a Path>,
    pub is_work: bool,
    /// The mode the candidate's attempt would run at.
    pub mode: EffectiveMode,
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
    /// The mode the attempt runs at.
    pub mode: EffectiveMode,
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
    /// The disclosed package, the native thread to continue, and what the
    /// call's features let the driver do beyond reading.
    Disclosed {
        package: &'a Package,
        resume: Option<NativeBinding>,
        reach: super::permission::Reach,
    },
}

/// What a driver reports while its attempt runs, for the host to take in
/// before the attempt ends.
pub(crate) enum DriverEvent {
    /// The native turn the attempt runs as.
    Accepted { binding: NativeBinding },
    /// More of the answer's text, added to the turn's live preview.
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
    /// A tool call of the native turn, as it stands now: the host records
    /// it on the attempt; the session's history keeps only MiuMiu's own
    /// conversation.
    Activity { call: ToolActivity },
    /// How full the native session's context window is. Shown, never
    /// charged: no token was spent by it.
    ContextUsage { used: u64, size: u64 },
    /// The driver answered a request for permission by itself, as the
    /// attempt's mode decides; the host records the answer.
    Decided { id: String, description: String, allowed: bool },
    /// The driver asks the owner to decide a request the attempt's mode
    /// does not decide by itself. The host answers at once what the owner
    /// already accepted for the session, and otherwise once the owner
    /// decides, the request expires, or the attempt stops.
    Approval { request: AskedApproval, answer: tokio::sync::oneshot::Sender<Verdict> },
    /// The native session left the attempt's mode for a wider one, so the
    /// attempt may have changed what its mode forbids (review R24): from now
    /// on it awaits reconciliation, and the driver cancels its turn.
    Widened { reason: String },
}

/// A tool call of a native turn, merged from every report of it so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ToolActivity {
    /// The tool call's id in the native session.
    pub id: String,
    /// The kind the native protocol names it by.
    pub kind: String,
    pub title: String,
    pub status: String,
    pub locations: Vec<PathBuf>,
}

impl ToolActivity {
    /// Whether the call may have changed something: of any kind but the
    /// protocol's read, search and think.
    pub(crate) fn may_change(&self) -> bool {
        !matches!(self.kind.as_str(), "read" | "search" | "think")
    }
}

/// What a driver asks the owner to decide: the request `id` (unique within
/// the attempt), the digest of the exact operation it releases, what it is
/// about across the session (`subject`, which a session grant matches), and
/// how the owner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AskedApproval {
    pub id: String,
    pub digest: String,
    pub kind: RequestKind,
    pub subject: String,
    pub description: String,
}

/// How the host answers a driver's request for the owner's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Accepted, once or for the session: allow it once.
    Allow,
    /// Declined, or expired unanswered: refuse it once.
    Reject,
    /// The owner cancelled the attempt, or it stopped or moved on.
    Cancel,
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
        check(builtin.id(), builtin.traits())?;
        let mut reserved = BTreeSet::from([builtin.id().to_owned()]);
        let mut enabled = BTreeMap::new();
        for driver in others {
            let id = driver.id().to_owned();
            check(&id, driver.traits())?;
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
