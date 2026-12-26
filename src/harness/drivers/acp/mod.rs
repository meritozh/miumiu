//! Agents run over the Agent Client Protocol (ACP), one confined process per
//! attempt: each `acpAgents` entry registers a driver of its id. An attempt
//! runs in the agent's session mode that the entry's table maps the
//! attempt's mode to (D1), and every permission the agent asks for is
//! answered by `permission::agent_disposition` at that mode: allowed once,
//! refused once, or put to the owner.
mod calls;
#[cfg(test)]
pub(crate) mod peer;
mod session;
#[cfg(test)]
mod tests;

mod client;
pub(crate) mod launch;
mod spec;
use super::{NativeBinding, Stamp};
use crate::harness::{
    driver::{DriverInput, DriverOutcome, DriverTraits, DriverTurn, HarnessDriver, Probe, ProbeTarget},
    ledger::AttemptRecord,
    permission::ModeRow,
    RoutingDecision,
};
use crate::tools::sandbox::Sandbox;
use anyhow::{ensure, Context, Result};
use launch::Connect;
use miumiu_contracts::permission::EffectiveMode;
use plugin_config::AcpAgentConfig;
use spec::{row_name, session_mode, AgentSpec};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// The longest prompt disclosed to an agent, as to every external driver.
const PROMPT_LIMIT: usize = 512 * 1024;
pub(crate) struct AcpDriver {
    spec: AgentSpec,
    connect: Box<dyn Connect>,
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
}

impl AcpDriver {
    pub(crate) fn new(id: String, config: AcpAgentConfig, connect: Box<dyn Connect>, sandbox: Arc<Sandbox>) -> Self {
        Self {
            spec: AgentSpec::new(id, config),
            connect,
            sandbox,
            introduced: Mutex::new(None),
        }
    }

    /// Whether an attempt at `mode` can run in `workspace`, and what it runs
    /// with. The entry must map the attempt's mode to a session mode of the
    /// agent.
    fn ready(&self, workspace: Option<&Path>, mode: &EffectiveMode) -> Result<Ready<'_>> {
        let row = ModeRow::of(mode);
        ensure!(
            session_mode(&self.spec.modes, row).is_some(),
            "acpAgents.{} maps no session mode to {}",
            self.spec.id,
            row_name(row)
        );
        let workspace = workspace.context("an ACP agent needs a workspace directory")?;
        let workspace = workspace
            .canonicalize()
            .with_context(|| format!("the workspace {} cannot be resolved", workspace.display()))?;
        ensure!(
            !self.sandbox.protects(&workspace),
            "the workspace {} is in a protected directory",
            workspace.display()
        );
        ensure!(self.sandbox.confines_processes(), "process confinement unavailable");
        let executable = self.connect.executable()?;
        Ok(Ready { workspace, executable })
    }

    /// The name and version the executable stamped `stamp` gave, if it is
    /// the one that last answered.
    fn introduction(&self, stamp: &Stamp) -> Option<String> {
        let known = self.introduced.lock().unwrap_or_else(|e| e.into_inner());
        known
            .as_ref()
            .filter(|(seen, _)| seen == stamp)
            .map(|(_, introduced)| introduced.clone())
    }

    fn keep(&self, stamp: Stamp, introduced: String) {
        *self.introduced.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, introduced));
    }

    /// What `run` needs before it starts the agent for `decision` at `mode`,
    /// or why it cannot.
    fn prepare(&self, decision: &RoutingDecision, prompt: &str, mode: &EffectiveMode) -> Result<Prepared<'_>> {
        let ready = self.ready(decision.workspace.as_deref(), mode)?;
        let revision = self.spec.revision(&ready.workspace);
        ensure!(
            decision.profile_rev.as_deref() == Some(revision.as_str()),
            "the agent's entry or workspace changed since routing"
        );
        ensure!(prompt.len() <= PROMPT_LIMIT, "external prompt exceeds disclosure limit");
        let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
        Ok(Prepared { ready, revision, stamp })
    }
}

#[async_trait::async_trait]
impl HarnessDriver for AcpDriver {
    fn id(&self) -> &str {
        &self.spec.id
    }

    fn traits(&self) -> &DriverTraits {
        &self.spec.traits
    }

    /// Resolves nothing but files: the version is what the executable said
    /// at its last attempt's `initialize`, until it changes. It refuses every
    /// Work round: a round runs in plan, and an agent's plan mode may answer
    /// with a plan that waits for confirmation instead of the round's report
    /// (agy's does).
    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        let probed = (|| {
            ensure!(!target.is_work, "an ACP agent runs no Work round");
            let ready = self.ready(target.workspace, &target.mode)?;
            let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
            let version = self.introduction(&stamp).unwrap_or_else(|| "not started yet".into());
            anyhow::Ok((self.spec.revision(&ready.workspace), version))
        })();
        match probed {
            Ok((profile_rev, version)) => Probe {
                available: true,
                reason: None,
                version,
                profile_rev,
                checkout_rev: None,
                model: None,
            },
            Err(error) => Probe {
                available: false,
                reason: Some(format!("{error:#}")),
                version: "unknown".into(),
                profile_rev: String::new(),
                checkout_rev: None,
                model: None,
            },
        }
    }

    async fn run(&self, turn: DriverTurn<'_>) -> Result<DriverOutcome> {
        let DriverInput::Disclosed { package, resume, reach } = turn.input else {
            return Ok(DriverOutcome::NotStarted {
                reason: "an ACP agent takes only disclosed text".into(),
            });
        };
        let Prepared { ready, revision, stamp } = match self.prepare(turn.decision, &package.prompt, &turn.mode) {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(DriverOutcome::NotStarted {
                    reason: format!("{error:#}"),
                })
            }
        };
        let agent = match self.connect.connect(&ready.workspace, &self.sandbox) {
            Ok(agent) => agent,
            Err(error) => {
                return Ok(DriverOutcome::NotStarted {
                    reason: format!("{error:#}"),
                })
            }
        };
        // A session opened under another revision (another workspace) is not continued.
        let resume = resume
            .filter(|binding| binding.profile_rev == revision)
            .map(|binding| binding.native_thread_id);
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
            agent: &self.spec.id,
            attempt_id: &turn.key.attempt_id,
            cwd: &ready.workspace,
            modes: Some(&self.spec.modes),
            mode: turn.mode,
            reach,
            jail: crate::harness::permission::Jail {
                roots: &roots,
                protects: &protects,
            },
            model: self.spec.model.as_deref(),
            resume: resume.as_deref(),
            prompt: &package.prompt,
            bind: &bind,
        };
        let ended = session::run(agent, &attempt, &turn.stop, &turn.events).await;
        if let Some(introduced) = ended.introduced {
            self.keep(stamp, introduced);
        }
        Ok(ended.outcome)
    }

    /// Never asked: an ACP agent is not observable.
    async fn observe(&self, _attempt: &AttemptRecord) -> Option<DriverOutcome> {
        None
    }
}
