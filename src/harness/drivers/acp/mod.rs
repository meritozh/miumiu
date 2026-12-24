//! Agents run over the Agent Client Protocol (ACP), one confined process per
//! attempt: each `acpAgents` entry registers a driver of its id. An attempt
//! runs in the agent's session mode that the entry's table maps the
//! attempt's mode to (D1), and every permission the agent asks for is
//! answered by `permission::acp_disposition` at that mode: allowed once,
//! refused once, or put to the owner.
mod calls;
mod process;
mod session;
#[cfg(test)]
pub(crate) mod peer;
#[cfg(test)]
mod tests;

pub(crate) use process::ConfinedAgent;

use super::{hash, NativeBinding, Stamp};
use crate::harness::{
    driver::{DriverInput, DriverInputKind, DriverModes, DriverOutcome, DriverTraits, DriverTurn, HarnessDriver, Probe, ProbeTarget, WorkspaceNeed},
    ledger::AttemptRecord,
    permission::ModeRow,
    RoutingDecision,
};
use crate::tools::{confinement::Confinement, sandbox::Sandbox};
use agent_client_protocol::ByteStreams;
use anyhow::{ensure, Context, Result};
use miumiu_contracts::permission::{EffectiveMode, RuntimeMode, RuntimeModes};
use plugin_config::{AcpAgentConfig, AcpModes};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Outside the daemon and unmetered, given the disclosed text in a workspace
/// directory, able to continue its session, and not observable after a
/// restart: its turn lives only in the agent's own store. It runs the modes
/// its entry maps (`modes`).
const TRAITS: DriverTraits = DriverTraits {
    in_process: false,
    observable: false,
    meters_model_calls: false,
    input: DriverInputKind::DisclosedText,
    workspace: WorkspaceNeed::Optional,
    resumes_native_thread: true,
    modes: DriverModes::PlanOnly,
};
/// What names how the driver binds an attempt, in its profile revision.
const PROTOCOL_REV: &str = "acp-v1";
/// The longest prompt disclosed to an agent, as to every external driver.
const PROMPT_LIMIT: usize = 512 * 1024;
/// How much of the agent's stderr a failure's reason quotes: the end of it.
const QUOTED_STDERR: usize = 512;

/// Starts an agent for one connection: the confined process in the daemon, a
/// scripted peer in the tests.
#[async_trait::async_trait]
pub(crate) trait Launch: Send + Sync {
    /// The executable the agent starts from, or why it has none.
    fn executable(&self) -> std::result::Result<&Path, &str>;
    /// Starts the agent with `cwd` as its working directory, under `confinement`.
    async fn launch(&self, cwd: &Path, confinement: &Confinement) -> Result<Launched>;
}

/// A started agent: what the client writes to it and reads from it, and the
/// process behind them.
pub(crate) struct Launched {
    pub stdin: Box<dyn futures::AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn futures::AsyncRead + Send + Unpin>,
    pub process: Box<dyn Stop>,
}

#[async_trait::async_trait]
pub(crate) trait Stop: Send {
    /// Once the connection is gone, and with it the agent's stdin: lets the
    /// agent exit, stops it if it does not, and returns the end of what it
    /// wrote to stderr.
    async fn stop(self: Box<Self>) -> String;
}

pub(crate) struct AcpDriver {
    id: String,
    config: AcpAgentConfig,
    traits: DriverTraits,
    launcher: Box<dyn Launch>,
    sandbox: Arc<Sandbox>,
    /// The name and version the agent's executable last gave at
    /// `initialize`, by the stamp it had then: probes read it and start no
    /// process.
    introduced: Mutex<Option<(Stamp, String)>>,
}

/// What an attempt in a workspace needs, found without starting the agent.
struct Ready<'a> {
    workspace: PathBuf,
    executable: &'a Path,
}

/// What `run` starts the agent with: the attempt's needs, the revision it is
/// bound to, the stamp of the executable and the agent's confinement.
struct Prepared<'a> {
    ready: Ready<'a>,
    revision: String,
    stamp: Stamp,
    confinement: Confinement,
}

impl AcpDriver {
    /// The driver of the entry `acpAgents.<id>`, starting its agent through
    /// `launcher`, confined and kept out of protected directories by `sandbox`.
    pub(crate) fn new(id: String, config: AcpAgentConfig, launcher: Box<dyn Launch>, sandbox: Arc<Sandbox>) -> Self {
        let traits = DriverTraits { modes: driver_modes(&config.modes), ..TRAITS };
        Self { id, config, traits, launcher, sandbox, introduced: Mutex::new(None) }
    }

    /// Whether an attempt at `mode` can run in `workspace`, and what it runs
    /// with. The entry must map the attempt's mode to a session mode of the
    /// agent. A Work round's attempt runs only in plan: the agent reads the
    /// round's checkout, and the answer settles at the commit routing pinned.
    fn ready(&self, workspace: Option<&Path>, is_work: bool, mode: &EffectiveMode) -> Result<Ready<'_>> {
        let row = ModeRow::of(mode);
        ensure!(!is_work || row == ModeRow::Plan, "an ACP agent runs a Work round only in plan");
        ensure!(session_mode(&self.config.modes, row).is_some(), "acpAgents.{} maps no session mode to {}", self.id, row_name(row));
        let workspace = workspace.context("an ACP agent needs a workspace directory")?;
        let workspace = workspace.canonicalize().with_context(|| format!("the workspace {} cannot be resolved", workspace.display()))?;
        ensure!(!self.sandbox.protects(&workspace), "the workspace {} is in a protected directory", workspace.display());
        ensure!(self.sandbox.confines_processes(), "process confinement unavailable");
        let executable = self.launcher.executable().map_err(|reason| anyhow::anyhow!("{reason}"))?;
        Ok(Ready { workspace, executable })
    }

    /// The revision an attempt in `workspace` is bound to: the driver's id,
    /// its entry and the workspace a loaded session continues in. Nothing the
    /// executable reports of itself enters it, so an update of the agent
    /// leaves its sessions resumable.
    fn revision(&self, workspace: &Path) -> String {
        hash(serde_json::to_vec(&(PROTOCOL_REV, &self.id, &self.config, workspace)).expect("an ACP entry serializes"))
    }

    /// The name and version the executable stamped `stamp` gave, if it is
    /// the one that last answered.
    fn introduction(&self, stamp: &Stamp) -> Option<String> {
        let known = self.introduced.lock().unwrap_or_else(|e| e.into_inner());
        known.as_ref().filter(|(seen, _)| seen == stamp).map(|(_, introduced)| introduced.clone())
    }

    fn keep(&self, stamp: Stamp, introduced: String) {
        *self.introduced.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, introduced));
    }

    /// What `run` needs before it starts the agent for `decision` at `mode`,
    /// or why it cannot.
    fn prepare(&self, decision: &RoutingDecision, prompt: &str, mode: &EffectiveMode) -> Result<Prepared<'_>> {
        let ready = self.ready(decision.workspace.as_deref(), false, mode)?;
        let revision = self.revision(&ready.workspace);
        ensure!(decision.profile_rev.as_deref() == Some(revision.as_str()), "the agent's entry or workspace changed since routing");
        ensure!(prompt.len() <= PROMPT_LIMIT, "external prompt exceeds disclosure limit");
        let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
        let confinement = self.sandbox.agent_confinement()?;
        Ok(Prepared { ready, revision, stamp, confinement })
    }
}

#[async_trait::async_trait]
impl HarnessDriver for AcpDriver {
    fn id(&self) -> &str {
        &self.id
    }

    fn traits(&self) -> &DriverTraits {
        &self.traits
    }

    /// Resolves nothing but files: the version is what the executable said
    /// at its last attempt's `initialize`, until it changes. A Work round's
    /// candidate records the commit routing pinned, which its answer
    /// settles against.
    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        let probed = self.ready(target.workspace, target.is_work, &target.mode).and_then(|ready| {
            let checkout_rev = match target.is_work {
                true => Some(target.pinned_checkout.context("an ACP agent runs a Work round only on a Git checkout the round names")?.to_owned()),
                false => None,
            };
            let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
            let version = self.introduction(&stamp).unwrap_or_else(|| "not started yet".into());
            anyhow::Ok((self.revision(&ready.workspace), version, checkout_rev))
        });
        match probed {
            Ok((profile_rev, version, checkout_rev)) => Probe { available: true, reason: None, version, profile_rev, checkout_rev, model: None },
            Err(error) => Probe { available: false, reason: Some(format!("{error:#}")), version: "unknown".into(), profile_rev: String::new(), checkout_rev: None, model: None },
        }
    }

    async fn run(&self, turn: DriverTurn<'_>) -> Result<DriverOutcome> {
        let DriverInput::Disclosed { package, resume, reach } = turn.input else {
            return Ok(DriverOutcome::NotStarted { reason: "an ACP agent takes only disclosed text".into() });
        };
        let Prepared { ready, revision, stamp, confinement } = match self.prepare(turn.decision, &package.prompt, &turn.mode) {
            Ok(prepared) => prepared,
            Err(error) => return Ok(DriverOutcome::NotStarted { reason: format!("{error:#}") }),
        };
        let Launched { stdin, stdout, process } = match self.launcher.launch(&ready.workspace, &confinement).await {
            Ok(launched) => launched,
            Err(error) => return Ok(DriverOutcome::NotStarted { reason: format!("{error:#}") }),
        };
        // A session opened under another revision (another workspace) is not continued.
        let resume = resume.filter(|binding| binding.profile_rev == revision).map(|binding| binding.native_thread_id);
        let bind = |session: &str| NativeBinding {
            native_thread_id: session.to_owned(),
            turn_id: turn.key.attempt_id.clone(),
            profile_rev: revision.clone(),
            storage_id: String::new(),
        };
        let sandbox = self.sandbox.clone();
        let protects = move |path: &Path| sandbox.protects(path);
        let roots = [ready.workspace.clone()];
        let attempt = session::Attempt {
            agent: &self.id,
            attempt_id: &turn.key.attempt_id,
            cwd: &ready.workspace,
            modes: &self.config.modes,
            mode: turn.mode,
            reach,
            jail: crate::harness::permission::Jail { roots: &roots, protects: &protects },
            model: self.config.model.as_deref(),
            resume: resume.as_deref(),
            prompt: &package.prompt,
            bind: &bind,
        };
        let ended = session::run(ByteStreams::new(stdin, stdout), &attempt, &turn.stop, &turn.events).await;
        let stderr = process.stop().await;
        if let Some(introduced) = ended.introduced {
            self.keep(stamp, introduced);
        }
        Ok(quoting(ended.outcome, &stderr))
    }

    /// Never asked: an ACP agent is not observable.
    async fn observe(&self, _attempt: &AttemptRecord) -> Option<DriverOutcome> {
        None
    }
}

/// The modes an entry runs: the runtime modes its table maps, or plan alone
/// when it maps none.
fn driver_modes(modes: &AcpModes) -> DriverModes {
    let mapped: Vec<RuntimeMode> = RuntimeMode::ALL.into_iter().filter(|runtime| session_mode(modes, ModeRow::Runtime(*runtime)).is_some()).collect();
    match mapped.is_empty() {
        true => DriverModes::PlanOnly,
        false => DriverModes::Runtime(RuntimeModes::of(&mapped)),
    }
}

/// The agent's session mode the entry maps `row` to.
pub(super) fn session_mode(modes: &AcpModes, row: ModeRow) -> Option<&str> {
    match row {
        ModeRow::Plan => modes.plan.as_deref(),
        ModeRow::Runtime(RuntimeMode::ApprovalRequired) => modes.approval_required.as_deref(),
        ModeRow::Runtime(RuntimeMode::AutoAcceptEdits) => modes.auto_accept_edits.as_deref(),
        ModeRow::Runtime(RuntimeMode::Auto) => modes.auto.as_deref(),
        ModeRow::Runtime(RuntimeMode::FullAccess) => modes.full_access.as_deref(),
    }
}

/// The narrowest of MiuMiu's rows the entry maps to the agent's session
/// mode `id`; none for a mode the table does not know.
pub(super) fn narrowest_row(modes: &AcpModes, id: &str) -> Option<ModeRow> {
    std::iter::once(ModeRow::Plan)
        .chain(RuntimeMode::ALL.into_iter().map(ModeRow::Runtime))
        .find(|row| session_mode(modes, *row) == Some(id))
}

/// How the config names `row`.
fn row_name(row: ModeRow) -> String {
    match row {
        ModeRow::Plan => "plan".into(),
        ModeRow::Runtime(runtime) => serde_json::to_value(runtime).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default(),
    }
}

/// `outcome`, a failure quoting the end of what the agent wrote to stderr.
fn quoting(outcome: DriverOutcome, stderr: &str) -> DriverOutcome {
    if stderr.is_empty() {
        return outcome;
    }
    let mut start = stderr.len().saturating_sub(QUOTED_STDERR);
    while !stderr.is_char_boundary(start) {
        start += 1;
    }
    let quote = |reason: String| format!("{reason}; the agent wrote: {}", &stderr[start..]);
    match outcome {
        DriverOutcome::NotStarted { reason } => DriverOutcome::NotStarted { reason: quote(reason) },
        DriverOutcome::Failed { reason } => DriverOutcome::Failed { reason: quote(reason) },
        DriverOutcome::NeedsReconciliation { reason } => DriverOutcome::NeedsReconciliation { reason: quote(reason) },
        other => other,
    }
}
