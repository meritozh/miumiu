//! Codex, driven over its own `codex app-server` protocol (design §6): one
//! process per attempt in the owner's `~/.codex` (O3), speaking only the
//! stable surface, a Codex at least `FLOOR`. Codex runs its commands in its
//! own sandbox, which cannot start inside MiuMiu's `sandbox-exec`, so the
//! process is not wrapped in it (O5, design §6.10): Codex reaches what the
//! owner reaches, the daemon's data root included. Each turn carries the
//! permissions of the attempt's mode (§3.6), and a plan attempt's thread has
//! every MCP server off (§6.10); what Codex asks the client is answered by
//! `permission::agent_disposition` at that mode or put to the owner
//! (`requests`). After a restart a new process reads the turn back
//! from its thread (`observe`). Codex runs commands it trusts without
//! asking at every mode but plan, which MiuMiu cannot refuse, so it runs
//! only for a call that grants `process/shell` (R27).
mod protocol;
mod requests;
mod turn;
mod wire;
#[cfg(test)]
pub(crate) mod peer;
#[cfg(test)]
mod tests;

use super::{
    agent_process::{quoting, Containment, Launch, Launched},
    hash, NativeBinding, Stamp,
};
use crate::harness::{
    driver::{DriverInput, DriverInputKind, DriverModes, DriverOutcome, DriverTraits, DriverTurn, HarnessDriver, Probe, ProbeTarget, WorkspaceNeed},
    ledger::AttemptRecord,
    permission::{Jail, ModeRow},
};
use crate::tools::sandbox::Sandbox;
use anyhow::{ensure, Context, Result};
use miumiu_contracts::permission::{EffectiveMode, RuntimeMode, RuntimeModes};
use protocol::{ApprovalsReviewer, AskForApproval, InitializeResponse, SandboxMode, SandboxPolicy, TurnPolicy};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use wire::Wire;

/// The driver's id.
pub(crate) const ID: &str = "codex";
/// Outside the daemon and unmetered, given the disclosed text in a workspace
/// directory, able to continue its thread and to read a turn back after a
/// restart. It runs every mode, and only where the call grants a shell.
pub(crate) const TRAITS: DriverTraits = DriverTraits {
    in_process: false,
    observable: true,
    meters_model_calls: false,
    input: DriverInputKind::DisclosedText,
    workspace: WorkspaceNeed::Optional,
    resumes_native_thread: true,
    modes: DriverModes::Runtime(RuntimeModes::of(&RuntimeMode::ALL)),
    needs_shell: true,
};
/// What names how the driver binds an attempt, in its profile revision.
const PROTOCOL_REV: &str = "codex-app-server-v2";
/// The oldest Codex the driver speaks: the fixtures and the probes are of it
/// (design §6.1, §6.8), and the owner settled on it (O7).
const FLOOR: (u64, u64, u64) = (0, 179, 0);
/// The longest prompt disclosed to Codex, as to every external driver.
const PROMPT_LIMIT: usize = 512 * 1024;

/// What an executable's `initialize` showed: the Codex version it reports,
/// or why the driver does not speak to it.
pub(super) type Verdict = std::result::Result<String, String>;

/// Whether the driver speaks to the Codex that answered `initialize` with
/// `introduced`: its user agent starts `miumiu/<version>`, a version no
/// older than `FLOOR`; a pre-release of the floor is older.
pub(super) fn gate(introduced: &InitializeResponse) -> Verdict {
    let floor = format!("{}.{}.{}", FLOOR.0, FLOOR.1, FLOOR.2);
    let Some(version) = introduced.codex_version() else {
        return Err(format!("Codex {floor} or later is required; it introduced itself as `{}`", introduced.user_agent));
    };
    let (release, pre) = version.split_once(['-', '+']).map_or((version, false), |(release, rest)| (release, version.as_bytes()[release.len()] == b'-' && !rest.is_empty()));
    let numbers: Vec<Option<u64>> = release.split('.').map(|part| part.parse().ok()).collect();
    let newer = match numbers.as_slice() {
        [Some(major), Some(minor), Some(patch)] => (*major, *minor, *patch) > FLOOR || (*major, *minor, *patch) == FLOOR && !pre,
        _ => false,
    };
    match newer {
        true => Ok(version.to_owned()),
        false => Err(format!("Codex {floor} or later is required; this one reports `{version}`")),
    }
}

/// The permissions a turn at `mode` in `cwd` runs with (design §3.6): plan
/// reads only and never asks; approval-required asks before anything Codex
/// does not trust and reads only; auto-accept-edits writes in the workspace
/// and asks for more; auto has Codex's own reviewer answer that; full access
/// never asks, unsandboxed. No sandbox reaches the network but full
/// access's, which a call without `network/web` never runs at
/// (`permission::resolve`). Every row names its reviewer, so a turn never
/// inherits one an earlier turn of the thread set.
pub(super) fn turn_policy(mode: &EffectiveMode, cwd: &Path) -> TurnPolicy {
    let read_only = || SandboxPolicy::ReadOnly { network_access: false };
    let workspace = || SandboxPolicy::WorkspaceWrite { writable_roots: vec![cwd.to_owned()], network_access: false };
    let (approval_policy, approvals_reviewer, sandbox_policy) = match ModeRow::of(mode) {
        ModeRow::Plan => (AskForApproval::Never, ApprovalsReviewer::User, read_only()),
        ModeRow::Runtime(RuntimeMode::ApprovalRequired) => (AskForApproval::Untrusted, ApprovalsReviewer::User, read_only()),
        ModeRow::Runtime(RuntimeMode::AutoAcceptEdits) => (AskForApproval::OnRequest, ApprovalsReviewer::User, workspace()),
        ModeRow::Runtime(RuntimeMode::Auto) => (AskForApproval::OnRequest, ApprovalsReviewer::AutoReview, workspace()),
        ModeRow::Runtime(RuntimeMode::FullAccess) => (AskForApproval::Never, ApprovalsReviewer::User, SandboxPolicy::DangerFullAccess),
    };
    TurnPolicy { approval_policy, approvals_reviewer, sandbox_policy }
}

/// The thread's own sandbox for a turn's `policy`: the thread is opened as
/// wide as the turn, never wider.
pub(super) fn thread_sandbox(policy: &SandboxPolicy) -> SandboxMode {
    match policy {
        SandboxPolicy::ReadOnly { .. } => SandboxMode::ReadOnly,
        SandboxPolicy::WorkspaceWrite { .. } => SandboxMode::WorkspaceWrite,
        SandboxPolicy::DangerFullAccess => SandboxMode::DangerFullAccess,
    }
}

pub(crate) struct CodexDriver {
    launcher: Box<dyn Launch>,
    sandbox: Arc<Sandbox>,
    /// What the executable answered at its last `initialize`, by the stamp it
    /// had then: a probe starts Codex only for an executable it has no
    /// verdict on.
    verdict: Mutex<Option<(Stamp, Verdict)>>,
}

/// What an attempt in a workspace needs, found without starting Codex.
struct Ready<'a> {
    workspace: PathBuf,
    executable: &'a Path,
}

impl CodexDriver {
    /// The driver starting Codex through `launcher` (`codex app-server
    /// --stdio`) in its own sandbox, in a workspace `sandbox` does not
    /// protect, and kept by `sandbox` from what Codex asks to touch in a
    /// protected directory.
    pub(crate) fn new(launcher: Box<dyn Launch>, sandbox: Arc<Sandbox>) -> Self {
        Self { launcher, sandbox, verdict: Mutex::new(None) }
    }

    /// Whether an attempt at `mode` can run in `workspace`. A Work round's
    /// attempt runs only in plan: Codex reads the round's checkout, and the
    /// answer settles at the commit routing pinned.
    fn ready(&self, workspace: Option<&Path>, is_work: bool, mode: &EffectiveMode) -> Result<Ready<'_>> {
        ensure!(!is_work || ModeRow::of(mode) == ModeRow::Plan, "Codex runs a Work round only in plan");
        let workspace = workspace.context("Codex needs a workspace directory")?;
        let workspace = workspace.canonicalize().with_context(|| format!("the workspace {} cannot be resolved", workspace.display()))?;
        ensure!(!self.sandbox.protects(&workspace), "the workspace {} is in a protected directory", workspace.display());
        let executable = self.launcher.executable().map_err(|reason| anyhow::anyhow!("{reason}"))?;
        Ok(Ready { workspace, executable })
    }

    /// The revision an attempt in `workspace` is bound to: the driver and the
    /// workspace its thread runs in. Nothing Codex reports of itself enters
    /// it, so an update of Codex leaves its threads resumable and its turns
    /// observable.
    fn revision(&self, workspace: &Path) -> String {
        hash(serde_json::to_vec(&(PROTOCOL_REV, ID, workspace)).expect("a path serializes"))
    }

    fn verdict_of(&self, stamp: &Stamp) -> Option<Verdict> {
        let known = self.verdict.lock().unwrap_or_else(|e| e.into_inner());
        known.as_ref().filter(|(seen, _)| seen == stamp).map(|(_, verdict)| verdict.clone())
    }

    fn keep(&self, stamp: Stamp, verdict: Verdict) {
        *self.verdict.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, verdict));
    }

    /// Starts Codex in `workspace`, in its own sandbox.
    async fn launch(&self, workspace: &Path) -> Result<(Wire, Box<dyn super::agent_process::Stop>)> {
        let Launched { stdin, stdout, process } = self.launcher.launch(workspace, Containment::OwnSandbox).await?;
        Ok((Wire::new(stdin, stdout), process))
    }

    /// The version of the executable `ready` found: the verdict kept on it,
    /// or else what a Codex started for `initialize` alone answers. Only an
    /// answer is kept: a Codex that did not start or did not answer says
    /// nothing lasting about the executable.
    async fn version(&self, ready: &Ready<'_>) -> Result<String> {
        let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
        if let Some(verdict) = self.verdict_of(&stamp) {
            return verdict.map_err(anyhow::Error::msg);
        }
        let (wire, process) = self.launch(&ready.workspace).await?;
        let introduced = turn::introduce_alone(wire).await;
        let stderr = process.stop().await;
        let verdict = introduced.with_context(|| format!("Codex did not introduce itself{}", quoted(&stderr)))?;
        self.keep(stamp, verdict.clone());
        verdict.map_err(anyhow::Error::msg)
    }
}

/// The end of what Codex wrote to stderr, for a reason.
fn quoted(stderr: &str) -> String {
    match stderr.is_empty() {
        true => String::new(),
        false => format!("; it wrote: {}", stderr.chars().rev().take(512).collect::<Vec<_>>().into_iter().rev().collect::<String>()),
    }
}

#[async_trait::async_trait]
impl HarnessDriver for CodexDriver {
    fn id(&self) -> &str {
        ID
    }

    fn traits(&self) -> &DriverTraits {
        &TRAITS
    }

    /// Resolves the workspace and the executable, and the executable's
    /// version: kept from its last `initialize`, or asked of a Codex started
    /// for that alone. A Work round's candidate records the commit routing
    /// pinned, which its answer settles against.
    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        let probed = async {
            let ready = self.ready(target.workspace, target.is_work, &target.mode)?;
            let checkout_rev = match target.is_work {
                true => Some(target.pinned_checkout.context("Codex runs a Work round only on a Git checkout the round names")?.to_owned()),
                false => None,
            };
            let version = self.version(&ready).await?;
            anyhow::Ok((self.revision(&ready.workspace), version, checkout_rev))
        };
        match probed.await {
            Ok((profile_rev, version, checkout_rev)) => {
                Probe { available: true, reason: None, version: format!("codex-app-server/{version}"), profile_rev, checkout_rev, model: None }
            }
            Err(error) => Probe { available: false, reason: Some(format!("{error:#}")), version: "unknown".into(), profile_rev: String::new(), checkout_rev: None, model: None },
        }
    }

    async fn run(&self, turn: DriverTurn<'_>) -> Result<DriverOutcome> {
        let DriverInput::Disclosed { package, resume, reach } = turn.input else {
            return Ok(DriverOutcome::NotStarted { reason: "Codex takes only disclosed text".into() });
        };
        let prepared = (|| {
            let ready = self.ready(turn.decision.workspace.as_deref(), false, &turn.mode)?;
            let revision = self.revision(&ready.workspace);
            ensure!(turn.decision.profile_rev.as_deref() == Some(revision.as_str()), "the workspace changed since routing");
            ensure!(package.prompt.len() <= PROMPT_LIMIT, "external prompt exceeds disclosure limit");
            let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
            if let Some(Err(reason)) = self.verdict_of(&stamp) {
                anyhow::bail!(reason);
            }
            anyhow::Ok((ready, revision, stamp))
        })();
        let (ready, revision, stamp) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Ok(DriverOutcome::NotStarted { reason: format!("{error:#}") }),
        };
        let (wire, process) = match self.launch(&ready.workspace).await {
            Ok(launched) => launched,
            Err(error) => return Ok(DriverOutcome::NotStarted { reason: format!("{error:#}") }),
        };
        // A thread opened in another workspace is not continued.
        let resume = resume.filter(|binding| binding.profile_rev == revision).map(|binding| binding.native_thread_id);
        let bind = |thread: &str| NativeBinding {
            native_thread_id: thread.to_owned(),
            turn_id: turn.key.attempt_id.clone(),
            profile_rev: revision.clone(),
            storage_id: String::new(),
        };
        let sandbox = self.sandbox.clone();
        let protects = move |path: &Path| sandbox.protects(path);
        let roots = [ready.workspace.clone()];
        let attempt = turn::Attempt {
            attempt_id: &turn.key.attempt_id,
            cwd: &ready.workspace,
            mode: turn.mode,
            reach,
            jail: Jail { roots: &roots, protects: &protects },
            resume: resume.as_deref(),
            prompt: &package.prompt,
            bind: &bind,
        };
        let ended = turn::run(wire, &attempt, &turn.stop, &turn.events).await;
        let stderr = process.stop().await;
        if let Some(verdict) = ended.verdict {
            self.keep(stamp, verdict);
        }
        Ok(quoting(ended.outcome, &stderr))
    }

    /// Starts Codex in the attempt's workspace and reads its turn back from
    /// the thread it was bound to; none when that can no longer be told.
    async fn observe(&self, attempt: &AttemptRecord) -> Option<DriverOutcome> {
        let binding = attempt.native.as_ref()?;
        let observed = async {
            let ready = self.ready(attempt.scope.workspace.as_deref(), false, &attempt.scope.mode)?;
            ensure!(self.revision(&ready.workspace) == binding.profile_rev, "the attempt ran in another workspace");
            let stamp = Stamp::of(vec![ready.executable.to_owned()])?;
            if let Some(Err(reason)) = self.verdict_of(&stamp) {
                anyhow::bail!(reason);
            }
            let (wire, process) = self.launch(&ready.workspace).await?;
            let (verdict, observed) = turn::observe(wire, binding).await;
            process.stop().await;
            if let Some(verdict) = verdict {
                self.keep(stamp, verdict);
            }
            observed
        };
        match observed.await {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(attempt_id = %attempt.key.attempt_id, error = %format!("{error:#}"), "Codex could not read the turn back");
                None
            }
        }
    }
}
