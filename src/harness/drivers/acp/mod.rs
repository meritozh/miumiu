//! One ACP v2 attempt protocol for every configured external harness.
mod calls;
mod client;
mod harnesses;
mod launch;
#[cfg(test)]
pub(crate) mod peer;
mod session;
mod spec;
#[cfg(test)]
mod tests;

use super::{NativeBinding, Stamp};
use crate::harness::{
    driver::{DriverInput, DriverOutcome, DriverTraits, DriverTurn, HarnessDriver, Probe, ProbeTarget},
    ledger::AttemptRecord,
    permission::ModeRow,
    RoutingDecision,
};
use crate::tools::sandbox::Sandbox;
use anyhow::{ensure, Context, Result};
pub(crate) use harnesses::driver_for;
use launch::Connect;
pub(crate) use launch::Env;
use miumiu_contracts::permission::EffectiveMode;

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
    /// The version verified at probe or received during initialize, by executable stamp.
    introduced: Mutex<Option<(Stamp, String)>>,
}

/// What an attempt in a workspace needs, found without starting the agent.
struct Ready<'a> {
    workspace: PathBuf,
    executable: &'a Path,
}

/// What `run` starts the agent with: the attempt's needs, the revision it is
/// bound to, and the stamp of the executable.
struct Prepared<'a> {
    ready: Ready<'a>,
    revision: String,
    stamp: Stamp,
}

impl AcpDriver {
    fn from_spec(spec: AgentSpec, connect: Box<dyn Connect>, sandbox: Arc<Sandbox>) -> Self {
        Self {
            spec,
            connect,
            sandbox,
            introduced: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        id: String,
        config: plugin_config::CustomAgent,
        connect: Box<dyn Connect>,
        sandbox: Arc<Sandbox>,
    ) -> Self {
        Self::from_spec(harnesses::custom_spec(&id, &config), connect, sandbox)
    }

    /// Whether an attempt at `mode` can run in `workspace`, and what it runs
    /// with. The entry must map the attempt's mode to a session mode of the
    /// agent.
    fn ready(&self, workspace: Option<&Path>, mode: &EffectiveMode) -> Result<Ready<'_>> {
        let row = ModeRow::of(mode);
        ensure!(
            self.spec.hold.table().is_none_or(|modes| session_mode(modes, row).is_some()),
            "harnesses.{} maps no session mode to {}",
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

    async fn version(&self, stamp: Stamp) -> Result<String> {
        if let Some(known) = self.introduction(&stamp) {
            return Ok(known);
        }
        let Some(check) = self.connect.version() else {
            return Ok("not started yet".into());
        };
        let version = check.await?;
        self.keep(stamp, version.clone());
        Ok(version)
    }

    fn keep(&self, stamp: Stamp, introduced: String) {
        *self.introduced.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, introduced));
    }

    /// What `run` needs before it starts the agent for `decision` at `mode`,
    /// or why it cannot.
    fn prepare(&self, decision: &RoutingDecision, prompt: &str, mode: &EffectiveMode) -> Result<Prepared<'_>> {
        let ready = self.ready(decision.workspace.as_deref(), mode)?;
        let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
        let revision = self.spec.revision(&ready.workspace, &stamp)?;
        ensure!(
            decision.profile_rev.as_deref() == Some(revision.as_str()),
            "the agent's entry, executable or workspace changed since routing"
        );
        ensure!(prompt.len() <= PROMPT_LIMIT, "external prompt exceeds disclosure limit");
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

    fn resumes_in(&self, mode: &EffectiveMode) -> bool {
        self.spec.traits.resumes_native_thread && !(self.spec.fresh_plan && ModeRow::of(mode) == ModeRow::Plan)
    }

    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        let probed = async {
            ensure!(!target.is_work || self.spec.work_rounds, "an ACP agent runs no Work round");
            ensure!(
                !target.is_work || ModeRow::of(&target.mode) == ModeRow::Plan,
                "an external Work round requires plan"
            );
            let ready = self.ready(target.workspace, &target.mode)?;
            let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
            let revision = self.spec.revision(&ready.workspace, &stamp)?;
            let version = self.version(stamp).await?;
            let checkout = if target.is_work {
                Some(
                    target
                        .pinned_checkout
                        .context("a Work round needs a pinned Git checkout")?
                        .to_owned(),
                )
            } else {
                None
            };
            anyhow::Ok((revision, version, checkout))
        }
        .await;
        match probed {
            Ok((profile_rev, version, checkout_rev)) => Probe {
                available: true,
                reason: None,
                version,
                profile_rev,
                checkout_rev,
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
        if resume.as_ref().is_some_and(|binding| binding.profile_rev != revision || !self.resumes_in(&turn.mode)) {
            return Ok(DriverOutcome::NotStarted { reason: "the native session no longer matches the admitted turn".into() });
        }
        // Verify the executable before connecting.
        if let Err(error) = self.version(stamp.clone()).await {
            return Ok(DriverOutcome::NotStarted {
                reason: format!("{error:#}"),
            });
        }
        let row = ModeRow::of(&turn.mode);
        let agent = match self.connect.connect(&ready.workspace, row, self.spec.hold.permission(row)) {
            Ok(agent) => agent,
            Err(error) => {
                return Ok(DriverOutcome::NotStarted {
                    reason: format!("{error:#}"),
                })
            }
        };
        let resume = resume.map(|binding| binding.native_thread_id);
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
            modes: self.spec.hold.table(),
            usage: self.spec.usage,
            mode: turn.mode,
            reach,
            jail: crate::harness::permission::Jail {
                roots: &roots,
                protects: &protects,
            },
            model: self.spec.session_model.as_deref(),
            resume: resume.as_deref(),
            prompt: &package.prompt,
            bind: &bind,
        };
        let ended = session::run(agent, &attempt, &turn.stop, &turn.events).await;
        if let Some(introduced) = ended.introduced.filter(|_| self.introduction(&stamp).is_none()) {
            self.keep(stamp, introduced);
        }
        Ok(ended.outcome)
    }

    /// Never asked: an ACP agent is not observable.
    async fn observe(&self, _attempt: &AttemptRecord) -> Option<DriverOutcome> {
        None
    }
}
