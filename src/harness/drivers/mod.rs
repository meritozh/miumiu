//! External drivers operate only on host-projected Git blobs and bounded input.
//! Each native session has a private state directory under the owning daemon.
pub(crate) mod checkout;
mod claude;
mod codex;
mod process;

use anyhow::{ensure, Context, Result};
use checkout::Checkout;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalDriver {
    Codex,
    ClaudeCode,
}

pub use miumiu_contracts::harness::{
    ExternalEvent, ExternalOutcome, ExternalStart, NativeBinding, Probe,
};
pub(super) async fn emit(
    events: &mpsc::Sender<ExternalEvent>,
    event: ExternalEvent,
) -> Result<()> {
    events
        .send(event)
        .await
        .context("attempt event sink closed")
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
        events: &mpsc::Sender<ExternalEvent>,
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
        let evidence = ExternalEvent::Evidence {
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
        events: &mpsc::Sender<ExternalEvent>,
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
impl ExternalDriver {
    fn version(self) -> &'static str {
        match self {
            Self::Codex => codex::VERSION,
            Self::ClaudeCode => claude::VERSION,
        }
    }
    async fn prepare(self, root: &Path, workspace: &Path) -> Result<(Checkout, String)> {
        let checkout = Checkout::open(workspace)
            .await
            .context("a fixed readable Git checkout is required")?;
        let tmp = tempfile::tempdir_in(NativeState::parent(root)?)?;
        let scratch = NativeState {
            id: String::new(),
            root: tmp.path().to_owned(),
            cwd: tmp.path().to_owned(),
        };
        let config = match self {
            Self::Codex => codex::probe(&scratch).await?,
            Self::ClaudeCode => claude::probe(&scratch).await?,
        };
        let revision = self.revision(&checkout, &config)?;
        Ok((checkout, revision))
    }
    fn revision(self, checkout: &Checkout, config: &str) -> Result<String> {
        let meta = checkout.root.metadata()?;
        Ok(hash(serde_json::to_vec(&(
            PROTOCOL_REV,
            self.version(),
            config,
            &checkout.root,
            meta.dev(),
            meta.ino(),
            &checkout.commit,
        ))?))
    }
    pub async fn probe(self, state_root: &Path, workspace: &Path) -> Probe {
        match self.prepare(state_root, workspace).await {
            Ok((checkout, profile_rev)) => Probe {
                available: true,
                version: self.version().into(),
                reason: None,
                profile_rev,
                checkout_rev: Some(checkout.commit),
            },
            Err(e) => Probe {
                available: false,
                version: self.version().into(),
                reason: Some(e.to_string()),
                profile_rev: String::new(),
                checkout_rev: None,
            },
        }
    }
    pub async fn run(
        self,
        state_root: &Path,
        request: ExternalStart,
        cancellation: CancellationToken,
        events: mpsc::Sender<ExternalEvent>,
    ) -> ExternalOutcome {
        let prepare = async {
            ensure!(
                !request.run_id.is_empty() && !request.attempt_id.is_empty() && request.fence > 0,
                "invalid dispatch binding"
            );
            ensure!(
                request.prompt.len() <= 512 * 1024,
                "external prompt exceeds disclosure limit"
            );
            let (checkout, rev) = self.prepare(state_root, &request.workspace).await?;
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
            _ = cancellation.cancelled() => return ExternalOutcome::Cancelled,
            result = prepare => result
        } {
            Ok(v) => v,
            Err(e) => {
                return ExternalOutcome::NotStarted {
                    reason: e.to_string(),
                }
            }
        };
        match self {
            Self::Codex => codex::run(&state, &checkout, &request, cancellation, events).await,
            Self::ClaudeCode => {
                claude::run(&state, &checkout, &request, cancellation, events).await
            }
        }
    }
    pub async fn observe(
        self,
        state_root: &Path,
        workspace: &Path,
        binding: &NativeBinding,
    ) -> Option<ExternalOutcome> {
        let result = async {
            let (_, rev) = self.prepare(state_root, workspace).await?;
            ensure!(
                rev == binding.profile_rev,
                "bound checkout or profile changed"
            );
            let state = NativeState::reopen(state_root, binding)?;
            match self {
                Self::Codex => codex::observe(&state, binding).await,
                Self::ClaudeCode => claude::observe(&state, binding).await,
            }
        }
        .await;
        result.ok().flatten()
    }
}

fn terminal_text(text: &str) -> Result<String> {
    ensure!(
        !text.trim().is_empty() && text.len() <= 1024 * 1024,
        "missing or oversized report"
    );
    Ok(text.to_owned())
}
