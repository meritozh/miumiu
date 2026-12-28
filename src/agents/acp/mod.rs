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

use crate::kernel::ports::{
    ExternalAgent, ExternalEnd, ExternalSpec, ExternalTarget, Observed, Probe,
};
use crate::tools::sandbox::Sandbox;
use anyhow::{ensure, Context, Result};
pub use harnesses::{driver_for, external_drivers};
pub(crate) use harnesses::configured_drivers;
use launch::Connect;
pub use launch::Env;
use miumiu_contracts::harness::{DriverTraits, NativeBinding};
use miumiu_contracts::permission::EffectiveMode;
use miumiu_core::{
    brief::Disclosure,
    permission::{Jail, ModeRow},
};
use std::{os::unix::fs::MetadataExt, time::SystemTime};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use spec::{row_name, session_mode, AgentSpec};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// The longest prompt disclosed to an agent, as to every external driver.
const PROMPT_LIMIT: usize = 512 * 1024;
pub struct AcpDriver {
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
    fn ready(&self, workspace: &Path, mode: &EffectiveMode) -> Result<Ready<'_>> {
        let row = ModeRow::of(mode);
        ensure!(
            self.spec
                .hold
                .table()
                .is_none_or(|modes| session_mode(modes, row).is_some()),
            "harnesses.{} maps no session mode to {}",
            self.spec.id,
            row_name(row)
        );
        let workspace = workspace
            .canonicalize()
            .with_context(|| format!("the workspace {} cannot be resolved", workspace.display()))?;
        ensure!(
            !self.sandbox.protects(&workspace),
            "the workspace {} is in a protected directory",
            workspace.display()
        );
        let executable = self.connect.executable()?;
        Ok(Ready {
            workspace,
            executable,
        })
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

    /// Verify the probe against the executable and workspace at dispatch.
    fn prepare(&self, spec: &ExternalSpec, prompt: &str) -> Result<Prepared<'_>> {
        ensure!(
            spec.target.profile == self.spec.id,
            "wrong external profile"
        );
        let ready = self.ready(&spec.target.cwd, &spec.target.mode)?;
        let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
        let revision = self.spec.revision(&ready.workspace, &stamp)?;
        ensure!(
            spec.probe.profile_rev == revision,
            "the agent's entry, executable or workspace changed since routing"
        );
        ensure!(
            prompt.len() <= PROMPT_LIMIT,
            "external prompt exceeds disclosure limit"
        );
        Ok(Prepared {
            ready,
            revision,
            stamp,
        })
    }
}

impl AcpDriver {
    pub(crate) fn id(&self) -> &str {
        &self.spec.id
    }

    pub(crate) fn traits(&self) -> &DriverTraits {
        &self.spec.traits
    }

    pub(crate) fn resumes_in(&self, mode: &EffectiveMode) -> bool {
        self.spec.traits.resumes_native_thread
            && !(self.spec.fresh_plan && ModeRow::of(mode) == ModeRow::Plan)
    }
}

#[async_trait::async_trait]
impl ExternalAgent for AcpDriver {
    async fn probe(&self, target: &ExternalTarget) -> Result<Probe> {
        ensure!(target.profile == self.spec.id, "wrong external profile");
        let ready = self.ready(&target.cwd, &target.mode)?;
        let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
        Ok(Probe {
            profile_rev: self.spec.revision(&ready.workspace, &stamp)?,
            version: self.version(stamp).await?,
            checkout_rev: None,
            resumable: self.resumes_in(&target.mode),
        })
    }

    async fn prompt(
        &self,
        spec: &ExternalSpec,
        resume: Option<&NativeBinding>,
        input: Disclosure,
        events: mpsc::Sender<Observed>,
        stop: CancellationToken,
    ) -> Result<ExternalEnd> {
        let mode = spec.target.mode;
        let attempt_id = spec.key.0.to_string();
        let Prepared {
            ready,
            revision,
            stamp,
        } = match self.prepare(spec, &input.prompt) {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(ExternalEnd::NotStarted {
                    reason: format!("{error:#}"),
                })
            }
        };
        if resume
            .as_ref()
            .is_some_and(|binding| binding.profile_rev != revision || !self.resumes_in(&mode))
        {
            return Ok(ExternalEnd::NotStarted {
                reason: "the native session no longer matches the admitted turn".into(),
            });
        }
        // Verify the executable before connecting.
        if let Err(error) = self.version(stamp.clone()).await {
            return Ok(ExternalEnd::NotStarted {
                reason: format!("{error:#}"),
            });
        }
        let row = ModeRow::of(&mode);
        let agent =
            match self
                .connect
                .connect(&ready.workspace, row, self.spec.hold.permission(row))
            {
                Ok(agent) => agent,
                Err(error) => {
                    return Ok(ExternalEnd::NotStarted {
                        reason: format!("{error:#}"),
                    })
                }
            };
        let resume = resume.map(|binding| binding.native_thread_id.as_str());
        let bind = |session: &str| NativeBinding {
            native_thread_id: session.to_owned(),
            turn_id: attempt_id.clone(),
            profile_rev: revision.clone(),
            storage_id: String::new(),
        };
        let sandbox = self.sandbox.clone();
        let protects = move |path: &Path| sandbox.protects(path);
        let roots = [ready.workspace.clone()];
        let attempt = session::Attempt {
            agent: &self.spec.id,
            attempt_id: &attempt_id,
            cwd: &ready.workspace,
            modes: self.spec.hold.table(),
            usage: self.spec.usage,
            mode,
            reach: spec.reach,
            jail: Jail {
                roots: &roots,
                protects: &protects,
            },
            model: self.spec.session_model.as_deref(),
            resume,
            prompt: &input.prompt,
            bind: &bind,
        };
        let ended = session::run(agent, &attempt, &stop, &events).await;
        if let Some(introduced) = ended
            .introduced
            .filter(|_| self.introduction(&stamp).is_none())
        {
            self.keep(stamp, introduced);
        }
        Ok(ended.outcome)
    }
}

fn hash(data: impl AsRef<[u8]>) -> String {
    blake3::hash(data.as_ref()).to_hex().to_string()
}

/// One file a driver's process starts from: its canonical path, inode,
/// and the times its content and its inode last changed. A package manager
/// may restore an archive's modification time, but replacing or rewriting
/// the file always moves the inode change time.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Stamped {
    path: PathBuf,
    inode: u64,
    modified: SystemTime,
    changed: (i64, i64),
}

/// The files a driver's process starts from, as the file system names
/// them now.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Stamp(Vec<Stamped>);

impl Stamp {
    fn of(files: Vec<PathBuf>) -> Result<Self> {
        let stamped = files.into_iter().map(|file| {
            let path = file.canonicalize()?;
            let meta = path.metadata()?;
            anyhow::Ok(Stamped {
                inode: meta.ino(),
                modified: meta.modified()?,
                changed: (meta.ctime(), meta.ctime_nsec()),
                path,
            })
        });
        Ok(Self(stamped.collect::<Result<_>>()?))
    }
}
