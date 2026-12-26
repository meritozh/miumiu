//! The drivers of processes outside the daemon. The pinned-checkout reviewer,
//! the Claude SDK, operates only on host-projected Git blobs and bounded
//! input, each native session in a private state directory under the owning
//! daemon. ACP agents (`acp`) and Codex (`codex`) work in the turn's
//! workspace, each started as an `agent_process`: an ACP agent under the
//! external-agent sandbox profile, Codex in its own sandbox only.
mod acp;
mod agent_process;
mod claude;
mod codex;
mod process;
#[cfg(test)]
mod tests;

pub(crate) use acp::{driver_for, Env};
#[cfg(test)]
pub(crate) use acp::AcpDriver;
pub(crate) use agent_process::AgentProcess;
#[cfg(test)]
pub(crate) use acp::peer as acp_peer;
pub(crate) use claude::ClaudeSdkDriver;
pub(crate) use codex::CodexDriver;
#[cfg(test)]
pub(crate) use codex::TRAITS as CODEX_TRAITS;

use super::{
    driver::{DriverEvent, DriverInput, DriverInputKind, DriverModes, DriverOutcome, DriverTraits, DriverTurn, HarnessDriver, Probe, ProbeTarget, WorkspaceNeed},
    ledger::AttemptRecord,
};
use anyhow::{ensure, Context, Result};
use crate::tools::pinned_checkout::Checkout;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub use miumiu_contracts::harness::NativeBinding;

/// The Claude reviewer: out of the daemon, unmetered, given the disclosed
/// text, reading only the pinned commit (so only in plan), observable and
/// resumable through its native thread.
pub(super) const PINNED_REVIEW: DriverTraits = DriverTraits {
    in_process: false,
    observable: true,
    meters_model_calls: false,
    input: DriverInputKind::DisclosedText,
    workspace: WorkspaceNeed::PinnedCheckout,
    resumes_native_thread: true,
    modes: DriverModes::PlanOnly,
    needs_shell: false,
};

pub(super) async fn emit(
    events: &mpsc::Sender<DriverEvent>,
    event: DriverEvent,
) -> Result<()> {
    events
        .send(event)
        .await
        .context("attempt event sink closed")
}

/// What a reviewer's process is asked to run: one attempt's disclosed
/// prompt, bound to the attempt and the profile revision it was admitted on.
struct ExternalStart {
    run_id: String,
    attempt_id: String,
    fence: u64,
    profile_rev: String,
    workspace: PathBuf,
    prompt: String,
    resume: Option<NativeBinding>,
}

/// A backend can only receive a blob page after the host has committed the
/// exact text and its offset. Enumeration uses the same frozen tree.
struct ReviewReads<'a> {
    checkout: &'a Checkout,
    reads: usize,
    bytes: usize,
}
impl<'a> ReviewReads<'a> {
    fn new(checkout: &'a Checkout) -> Self {
        Self {
            checkout,
            reads: 0,
            bytes: 0,
        }
    }
    async fn tool(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        events: &mpsc::Sender<DriverEvent>,
    ) -> Result<serde_json::Value> {
        if name != "read_file" {
            return self.checkout.tool(name, args).await;
        }
        ensure!(
            self.reads < 32 && self.bytes < 512 * 1024,
            "review read budget exhausted"
        );
        let page = self.checkout.tool(name, args).await?;
        let text = page["text"].as_str().context("missing review text")?;
        ensure!(
            self.bytes + text.len() <= 512 * 1024,
            "review read budget exhausted"
        );
        let (ack, committed) = tokio::sync::oneshot::channel();
        let evidence = DriverEvent::Evidence {
            path: page["path"]
                .as_str()
                .context("missing review path")?
                .to_owned(),
            commit: page["commit"]
                .as_str()
                .context("missing review commit")?
                .to_owned(),
            blob: page["blob"]
                .as_str()
                .context("missing review blob")?
                .to_owned(),
            offset: page["offset"].as_u64().context("missing review offset")?,
            text: text.to_owned(),
            ack,
        };
        tokio::time::timeout(process::SETUP_TIMEOUT, async {
            events
                .send(evidence)
                .await
                .context("host evidence receiver closed")?;
            committed
                .await
                .context("host evidence acknowledgement lost")?
                .map_err(anyhow::Error::msg)
        })
        .await
        .context("host evidence acknowledgement timed out")??;
        self.reads += 1;
        self.bytes += text.len();
        Ok(page)
    }

    async fn answer_tool(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        stop: &CancellationToken,
        events: &mpsc::Sender<DriverEvent>,
    ) -> Result<(bool, String)> {
        let answer = if stop.is_cancelled() {
            Err(anyhow::anyhow!("attempt cannot read"))
        } else {
            self.tool(name, args, events).await
        };
        let ok = answer.is_ok() && !stop.is_cancelled();
        let text = match answer {
            Ok(v) if ok => serde_json::to_string(&v)?,
            Err(e) => e.to_string(),
            _ => "attempt stopping".into(),
        };
        Ok((ok, text))
    }
}

struct NativeState {
    id: String,
    root: PathBuf,
    cwd: PathBuf,
}

fn private_dir(path: &Path, new: bool) -> Result<()> {
    let result = fs::DirBuilder::new().mode(0o700).create(path);
    match result {
        Err(e) if !new && e.kind() == std::io::ErrorKind::AlreadyExists => {}
        other => other?,
    }
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0,
        "insecure native state directory"
    );
    Ok(())
}
impl NativeState {
    fn parent(state_root: &Path) -> Result<PathBuf> {
        let base = state_root.canonicalize()?.join("harness-native");
        private_dir(&base, false)?;
        Ok(base)
    }
    fn create(root: &Path, id: &str) -> Result<Self> {
        let home = Self::parent(root)?.join(id);
        private_dir(&home, true)?;
        let cwd = home.join("empty-workspace");
        private_dir(&cwd, true)?;
        Ok(Self {
            id: id.into(),
            root: home,
            cwd,
        })
    }
    fn reopen(root: &Path, binding: &NativeBinding) -> Result<Self> {
        ensure!(
            binding.storage_id.len() == 64
                && binding.storage_id.bytes().all(|v| v.is_ascii_hexdigit()),
            "invalid native storage handle"
        );
        let home = Self::parent(root)?.join(&binding.storage_id);
        let cwd = home.join("empty-workspace");
        ensure!(
            home.symlink_metadata()?.is_dir() && cwd.symlink_metadata()?.is_dir(),
            "native history missing"
        );
        Ok(Self {
            id: binding.storage_id.clone(),
            root: home,
            cwd,
        })
    }
}
fn hash(data: impl AsRef<[u8]>) -> String {
    blake3::hash(data.as_ref()).to_hex().to_string()
}
const PROTOCOL_REV: &str = "readonly-git-evidence-v2";

/// What a pinned-checkout reviewer (today only the Claude SDK) is: the
/// process it speaks to, and how it runs and recovers a turn. The checkout,
/// the private native state and the revision that binds them to an attempt
/// are below.
#[async_trait::async_trait]
trait Reviewer: Send + Sync {
    fn state_root(&self) -> &Path;
    /// The version MiuMiu pins it to, which its handshake requires.
    fn version(&self) -> &'static str;
    /// What names it in its profile revision.
    fn name(&self) -> &'static str;
    /// The digest of the profile it runs under, read without starting its
    /// process.
    fn profile(&self) -> Result<String>;
    /// The files its process starts from, found without starting it.
    fn executable(&self) -> Result<Vec<PathBuf>>;
    /// What its process last answered at a probe.
    fn verified(&self) -> &Verified;
    /// Starts its process in `scratch` and checks that the process holds
    /// the read-only profile.
    async fn handshake(&self, scratch: &NativeState) -> Result<()>;
    async fn turn(
        &self,
        state: &NativeState,
        checkout: &Checkout,
        start: &ExternalStart,
        stop: CancellationToken,
        events: mpsc::Sender<DriverEvent>,
    ) -> DriverOutcome;
    async fn recover(&self, state: &NativeState, binding: &NativeBinding) -> Result<Option<DriverOutcome>>;
}

/// The checkout at `workspace`, and the revision that binds an attempt to
/// it and to the reviewer's profile. Starts no process: nothing the
/// reviewer's executable reports of itself, its version included, enters
/// the revision, so an update of the tool leaves an attempt bound to it
/// observable and its native thread resumable.
async fn bind(reviewer: &impl Reviewer, workspace: &Path) -> Result<(Checkout, String)> {
    let checkout = Checkout::open(workspace)
        .await
        .context("a fixed readable Git checkout is required")?;
    let revision = revision(reviewer.name(), &reviewer.profile()?, &checkout)?;
    Ok((checkout, revision))
}

fn revision(name: &str, profile: &str, checkout: &Checkout) -> Result<String> {
    let meta = checkout.root.metadata()?;
    Ok(hash(serde_json::to_vec(&(
        PROTOCOL_REV,
        name,
        profile,
        &checkout.root,
        meta.dev(),
        meta.ino(),
        &checkout.commit,
    ))?))
}

/// One file a reviewer's process starts from: its canonical path, inode,
/// and the times its content and its inode last changed. A package manager
/// may restore an archive's modification time, but replacing or rewriting
/// the file always moves the inode change time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamped {
    path: PathBuf,
    inode: u64,
    modified: SystemTime,
    changed: (i64, i64),
}

/// The files a reviewer's process starts from, as the file system names
/// them now.
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// An executable that answered with a version its reviewer does not speak.
/// That lasts as long as the executable does, so a probe remembers it.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{tool} {required} is required for the read-only profile; this one reports `{reported}`")]
struct Incompatible {
    tool: &'static str,
    required: &'static str,
    reported: String,
}

/// What a reviewer's process last answered at a probe, by the stamp its
/// executable had then: that it passed the handshake, or the version that
/// kept it from passing. The reviewer pins its version and its handshake
/// requires it, so passing tells the version.
///
/// A version lasts as long as the executable does. A pass vouches for more:
/// the handshake also checks what the host configures around the executable
/// (the MCP servers Claude's session mounts), which can change while the
/// executable stays.
/// So a reviewer whose process then fails to start an attempt or to read a
/// thread forgets the verdict, and the next probe shakes hands again.
#[derive(Default)]
struct Verified(Mutex<Option<(Stamp, std::result::Result<(), Incompatible>)>>);

impl Verified {
    /// The verdict on `stamp`, if this is the executable last answered for.
    fn of(&self, stamp: &Stamp) -> Option<std::result::Result<(), Incompatible>> {
        let known = self.0.lock().unwrap_or_else(|e| e.into_inner());
        known.as_ref().filter(|(seen, _)| seen == stamp).map(|(_, verdict)| verdict.clone())
    }

    fn keep(&self, stamp: Stamp, verdict: std::result::Result<(), Incompatible>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, verdict));
    }

    /// Drops the verdict, whichever executable it was on.
    fn forget(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Checks the private directory every native session lives under, then
/// shakes hands with the reviewer's process in a scratch directory there
/// that goes away with it, unless the executable is the one last answered
/// for: a probe starts a process only the first time, once the executable
/// changed, and once a dispatch or an observation forgot the verdict. A
/// handshake that failed for any reason but the version is not kept: a
/// timeout, a process that would not start or a check after the version
/// says nothing lasting about the executable.
async fn handshake(reviewer: &impl Reviewer) -> Result<()> {
    let parent = NativeState::parent(reviewer.state_root())?;
    let stamp = Stamp::of(reviewer.executable()?)?;
    if let Some(verdict) = reviewer.verified().of(&stamp) {
        return Ok(verdict?);
    }
    let tmp = tempfile::tempdir_in(parent)?;
    let scratch = NativeState {
        id: String::new(),
        root: tmp.path().to_owned(),
        cwd: tmp.path().to_owned(),
    };
    let result = reviewer.handshake(&scratch).await;
    match &result {
        Ok(()) => reviewer.verified().keep(stamp, Ok(())),
        Err(e) => {
            if let Some(incompatible) = e.downcast_ref::<Incompatible>() {
                reviewer.verified().keep(stamp, Err(incompatible.clone()));
            }
        }
    }
    result
}

async fn probe(reviewer: &impl Reviewer, target: &ProbeTarget<'_>) -> Probe {
    let prepared = async {
        let workspace = target.workspace.context("missing workspace grant")?;
        let bound = bind(reviewer, workspace).await?;
        handshake(reviewer).await?;
        anyhow::Ok(bound)
    };
    match prepared.await {
        Ok((checkout, profile_rev)) => Probe {
            available: true,
            version: reviewer.version().into(),
            reason: None,
            profile_rev,
            checkout_rev: Some(checkout.commit),
            model: None,
        },
        Err(e) => Probe {
            available: false,
            version: reviewer.version().into(),
            reason: Some(e.to_string()),
            profile_rev: String::new(),
            checkout_rev: None,
            model: None,
        },
    }
}

async fn run(reviewer: &impl Reviewer, turn: DriverTurn<'_>) -> DriverOutcome {
    let DriverInput::Disclosed { package, resume, .. } = turn.input else {
        return DriverOutcome::NotStarted {
            reason: "a pinned-checkout reviewer takes only disclosed text".into(),
        };
    };
    let (Some(workspace), Some(profile_rev)) = (&turn.decision.workspace, &turn.decision.profile_rev) else {
        return DriverOutcome::NotStarted {
            reason: "checkout or profile revision missing".into(),
        };
    };
    let (stop, events) = (turn.stop, turn.events);
    let request = ExternalStart {
        attempt_id: turn.key.attempt_id.clone(),
        run_id: turn.key.run_id.clone(),
        fence: turn.key.fence,
        profile_rev: profile_rev.clone(),
        workspace: workspace.clone(),
        prompt: package.prompt.clone(),
        resume,
    };
    let state_root = reviewer.state_root();
    let setup = async {
        ensure!(
            !request.run_id.is_empty() && !request.attempt_id.is_empty() && request.fence > 0,
            "invalid dispatch binding"
        );
        ensure!(
            request.prompt.len() <= 512 * 1024,
            "external prompt exceeds disclosure limit"
        );
        let (checkout, rev) = bind(reviewer, &request.workspace).await?;
        ensure!(
            rev == request.profile_rev,
            "harness profile, credentials or checkout changed"
        );
        let state = if let Some(binding) = &request.resume {
            ensure!(
                binding.profile_rev == rev,
                "native history disclosure scope changed"
            );
            NativeState::reopen(state_root, binding)?
        } else {
            let id = hash(serde_json::to_vec(&(
                &request.run_id,
                &request.attempt_id,
                request.fence,
            ))?);
            NativeState::create(state_root, &id)?
        };
        anyhow::Ok((checkout, state))
    };
    let (checkout, state) = match tokio::select! {
        biased;
        _ = stop.cancelled() => return DriverOutcome::Cancelled,
        result = setup => result
    } {
        Ok(v) => v,
        Err(e) => {
            return DriverOutcome::NotStarted {
                reason: e.to_string(),
            }
        }
    };
    let outcome = reviewer.turn(&state, &checkout, &request, stop, events).await;
    // The turn did not start, perhaps because the process failed a check
    // the last probe's pass vouched for: the next probe shakes hands again.
    if matches!(outcome, DriverOutcome::NotStarted { .. }) {
        reviewer.verified().forget();
    }
    outcome
}

async fn observe(reviewer: &impl Reviewer, attempt: &AttemptRecord) -> Option<DriverOutcome> {
    let (Some(binding), Some(workspace)) = (&attempt.native, &attempt.scope.workspace) else {
        return None;
    };
    let result = async {
        let (_, rev) = bind(reviewer, workspace).await?;
        ensure!(
            rev == binding.profile_rev,
            "bound checkout or profile changed"
        );
        let state = NativeState::reopen(reviewer.state_root(), binding)?;
        let recovered = reviewer.recover(&state, binding).await;
        // As in `run`: the thread could not be read, perhaps because the
        // process failed a check the last probe's pass vouched for.
        if recovered.is_err() {
            reviewer.verified().forget();
        }
        recovered
    }
    .await;
    result.ok().flatten()
}

fn terminal_text(text: &str) -> Result<String> {
    ensure!(
        !text.trim().is_empty() && text.len() <= 1024 * 1024,
        "missing or oversized report"
    );
    Ok(text.to_owned())
}
