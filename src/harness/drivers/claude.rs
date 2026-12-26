use super::{
    process::{command, Connection, SETUP_TIMEOUT},
    *,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use tokio::time::{timeout, Instant};
use uuid::Uuid;

pub(super) const VERSION: &str = "claude-agent-sdk/0.3.358";
const ADAPTER: &str = include_str!("claude-sdk/adapter.mjs");
/// The installed SDK's manifest, under the adapter directory.
pub(super) const MANIFEST: &str = "node_modules/@anthropic-ai/claude-agent-sdk/package.json";

fn sdk_root() -> Result<PathBuf> {
    let path = std::env::var_os("MIUMIU_CLAUDE_SDK_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/harness/drivers/claude-sdk")
        });
    ensure!(path.is_absolute(), "Claude SDK directory must be absolute");
    ensure!(
        path.join(MANIFEST).is_file(),
        "pinned @anthropic-ai/claude-agent-sdk 0.3.358 is not installed in the adapter directory"
    );
    path.canonicalize()
        .context("Claude SDK directory unavailable")
}

/// Checks, from its manifest, that the SDK installed at `sdk` is the pinned
/// one. The adapter speaks only that SDK and exits before it answers when
/// it finds another, so this is told before Node starts, as a version the
/// probe can keep.
pub(super) fn installed(sdk: &Path) -> Result<()> {
    let read = || anyhow::Ok(serde_json::from_slice::<Value>(&std::fs::read(sdk.join(MANIFEST))?)?);
    let manifest = read().context("Claude Agent SDK manifest unreadable")?;
    let reported = manifest["version"]
        .as_str()
        .context("Claude Agent SDK manifest names no version")?;
    let pinned = VERSION.trim_start_matches("claude-agent-sdk/");
    if reported != pinned {
        return Err(Incompatible {
            tool: "Claude Agent SDK",
            required: pinned,
            reported: reported.into(),
        }
        .into());
    }
    Ok(())
}

/// The Node.js on the daemon's `PATH`.
fn node() -> Result<PathBuf> {
    Ok(std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .filter(|d| d.is_absolute())
                .map(|p| p.join("node"))
                .find(|p| p.is_file())
        })
        .context("Node.js executable unavailable")?
        .canonicalize()?)
}
/// What a Claude session starts: the pinned SDK, the Node.js that runs its
/// adapter, and the daemon's API key.
struct Launch {
    sdk: PathBuf,
    node: PathBuf,
    key: String,
}
impl Launch {
    fn resolve() -> Result<Self> {
        let sdk = sdk_root()?;
        let node = node()?;
        let key = std::env::var("ANTHROPIC_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .context("Claude SDK read-only profile requires ANTHROPIC_API_KEY")?;
        Ok(Self { sdk, node, key })
    }

    /// Binds a profile revision to everything the session starts.
    fn fingerprint(&self) -> Result<String> {
        Ok(hash(serde_json::to_vec(&(
            VERSION,
            hash(ADAPTER),
            &self.sdk,
            &self.node,
            hash(&self.key),
        ))?))
    }
}

struct Session {
    wire: Connection,
    session: String,
    turn: String,
    fingerprint: String,
}
impl Session {
    async fn open(launch: &Launch, state: &NativeState, resume: Option<&NativeBinding>) -> Result<Self> {
        installed(&launch.sdk)?;
        let fingerprint = launch.fingerprint()?;
        let mut cmd = command(&launch.node, &state.cwd);
        cmd.env("HOME", &state.root)
            .env("CLAUDE_CONFIG_DIR", state.root.join("claude"))
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("ANTHROPIC_API_KEY", &launch.key)
            .args(["--input-type=module", "--eval", ADAPTER])
            .arg(&launch.sdk);
        let mut wire = Connection::spawn(cmd)?;
        let session = resume
            .map(|b| b.native_thread_id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let turn = Uuid::new_v4().to_string();
        wire.send(
            &json!({"kind":"initialize","session":session,"turn":turn,"resume":resume.is_some()}),
        )
        .await?;
        let ready = timeout(SETUP_TIMEOUT, wire.recv())
            .await
            .context("Claude SDK probe timed out")??;
        ensure!(
            ready["kind"] == "ready" && ready["sdk"] == "0.3.358" && ready["cli"] == "2.1.358",
            "Claude SDK read-only handshake failed"
        );
        Ok(Self {
            wire,
            session,
            turn,
            fingerprint,
        })
    }
}

pub(super) async fn run(
    state: &NativeState,
    checkout: &Checkout,
    req: &ExternalStart,
    stop: CancellationToken,
    events: mpsc::Sender<DriverEvent>,
) -> DriverOutcome {
    let opened = async { Session::open(&Launch::resolve()?, state, req.resume.as_ref()).await };
    let mut peer = match opened.await {
        Ok(p) => p,
        Err(e) => {
            return DriverOutcome::NotStarted {
                reason: e.to_string(),
            }
        }
    };
    let binding = NativeBinding {
        native_thread_id: peer.session.clone(),
        turn_id: peer.turn.clone(),
        storage_id: state.id.clone(),
        profile_rev: req.profile_rev.clone(),
    };
    let result = if revision(VERSION, &peer.fingerprint, checkout)
        .ok()
        .as_ref()
        != Some(&req.profile_rev)
    {
        Ok(DriverOutcome::NotStarted {
            reason: "Claude profile changed after selection".into(),
        })
    } else if stop.is_cancelled() {
        Ok(DriverOutcome::Cancelled)
    } else {
        drive(
            &mut peer.wire,
            &binding,
            &req.prompt,
            checkout,
            &stop,
            events,
        )
        .await
    };
    peer.wire.close().await;
    result.unwrap_or_else(|e| DriverOutcome::NeedsReconciliation {
        reason: e.to_string(),
    })
}

async fn drive(
    wire: &mut Connection,
    binding: &NativeBinding,
    prompt: &str,
    checkout: &Checkout,
    stop: &CancellationToken,
    events: mpsc::Sender<DriverEvent>,
) -> Result<DriverOutcome> {
    wire.send(
        &json!({"kind":"start","session":binding.native_thread_id,"turn":binding.turn_id,"prompt":prompt}),
    )
    .await?;
    let mut accepted = false;
    let mut reads = ReviewReads::new(checkout);
    let mut stop_deadline = None;
    let mut receipt_deadline = Some(Instant::now() + SETUP_TIMEOUT);
    loop {
        if stop.is_cancelled() && stop_deadline.is_none() {
            wire.send(
                &json!({"kind":"interrupt","session":binding.native_thread_id,"turn":binding.turn_id}),
            )
            .await?;
            stop_deadline = Some(Instant::now() + Duration::from_secs(10));
        }
        let msg = tokio::select! {
            biased;
            _ = stop.cancelled(), if stop_deadline.is_none() => continue,
            m = wire.recv_until(stop_deadline.or(receipt_deadline), "Claude SDK outcome unknown") => m?,
        };
        ensure!(
            msg["session"] == binding.native_thread_id && msg["turn"] == binding.turn_id,
            "Claude returned no bound outcome"
        );
        match msg["kind"].as_str() {
            Some("accepted") if !accepted => {
                accepted = true;
                receipt_deadline = None;
                emit(
                    &events,
                    DriverEvent::Accepted {
                        binding: binding.clone(),
                    },
                )
                .await?;
            }
            Some("read") => {
                let (ok, text) = if accepted {
                    reads
                        .answer_tool(
                            msg["tool"].as_str().unwrap_or(""),
                            &msg["args"],
                            stop,
                            &events,
                        )
                        .await?
                } else {
                    (false, "attempt cannot read".into())
                };
                wire.send(&json!({"kind":"read_result","id":msg["id"],"ok":ok,"text":text}))
                    .await?;
            }
            Some("progress") if accepted => {
                if let Some(s) = msg["text"].as_str() {
                    emit(&events, DriverEvent::Draft { text: s.into() }).await?;
                }
            }
            Some("result") if accepted => {
                if let (Some(input_tokens), Some(output_tokens)) =
                    (msg["input_tokens"].as_u64(), msg["output_tokens"].as_u64())
                {
                    emit(
                        &events,
                        DriverEvent::Usage {
                            input_tokens,
                            output_tokens,
                        },
                    )
                    .await?;
                }
                return outcome(&msg, binding);
            }
            _ => anyhow::bail!("unexpected Claude adapter event"),
        }
    }
}

fn outcome(msg: &Value, binding: &NativeBinding) -> Result<DriverOutcome> {
    ensure!(
        msg["kind"] == "result"
            && msg["session"] == binding.native_thread_id
            && msg["turn"] == binding.turn_id
            && msg["result_id"]
                .as_str()
                .is_some_and(|s| Uuid::parse_str(s).is_ok()),
        "Claude terminal receipt mismatch"
    );
    Ok(match msg["status"].as_str() {
        Some("completed") => DriverOutcome::Answered {
            text: terminal_text(msg["text"].as_str().context("missing Claude report")?)?,
            binding: binding.clone(),
        },
        Some("cancelled") => DriverOutcome::Cancelled,
        Some("failed") => DriverOutcome::Failed {
            reason: "Claude SDK reported a failed request".into(),
        },
        _ => DriverOutcome::NeedsReconciliation {
            reason: "Claude SDK terminal reason unknown".into(),
        },
    })
}
pub(super) async fn observe(
    state: &NativeState,
    binding: &NativeBinding,
) -> Result<Option<DriverOutcome>> {
    let turn = Uuid::parse_str(&binding.turn_id)?;
    let path = state.root.join(format!("receipt-{turn}.json"));
    let file = tokio::fs::File::open(path).await?;
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    file.take(4 * 1024 * 1024 + 1).read_to_end(&mut buf).await?;
    ensure!(buf.len() <= 4 * 1024 * 1024, "oversized Claude receipt");
    Ok(Some(outcome(&serde_json::from_slice(&buf)?, binding)?))
}

/// The Claude Agent SDK, through its Node adapter, reviewing a pinned
/// checkout read-only.
pub(crate) struct ClaudeSdkDriver {
    state_root: PathBuf,
    verified: Verified,
}

impl ClaudeSdkDriver {
    /// Keeps each native session in a private directory under `state_root`.
    pub(crate) fn new(state_root: PathBuf) -> Self {
        Self { state_root, verified: Verified::default() }
    }
}

#[async_trait::async_trait]
impl Reviewer for ClaudeSdkDriver {
    fn state_root(&self) -> &Path {
        &self.state_root
    }

    fn version(&self) -> &'static str {
        VERSION
    }

    /// The pinned SDK version, as it always was (D3): the SDK lives in
    /// MiuMiu's adapter directory and does not update itself.
    fn name(&self) -> &'static str {
        VERSION
    }

    fn profile(&self) -> Result<String> {
        Launch::resolve()?.fingerprint()
    }

    /// Node.js and the SDK, whose bundled Claude Code the handshake also
    /// checks: reinstalling the SDK rewrites its manifest.
    fn executable(&self) -> Result<Vec<PathBuf>> {
        Ok(vec![node()?, sdk_root()?.join(MANIFEST)])
    }

    fn verified(&self) -> &Verified {
        &self.verified
    }

    async fn handshake(&self, scratch: &NativeState) -> Result<()> {
        let mut session = Session::open(&Launch::resolve()?, scratch, None).await?;
        session.wire.close().await;
        Ok(())
    }

    async fn turn(
        &self,
        state: &NativeState,
        checkout: &Checkout,
        start: &ExternalStart,
        stop: CancellationToken,
        events: mpsc::Sender<DriverEvent>,
    ) -> DriverOutcome {
        run(state, checkout, start, stop, events).await
    }

    async fn recover(&self, state: &NativeState, binding: &NativeBinding) -> Result<Option<DriverOutcome>> {
        observe(state, binding).await
    }
}

#[async_trait::async_trait]
impl HarnessDriver for ClaudeSdkDriver {
    fn id(&self) -> &str {
        "claude-code"
    }

    fn traits(&self) -> &DriverTraits {
        &PINNED_REVIEW
    }

    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        super::probe(self, target).await
    }

    async fn run(&self, turn: DriverTurn<'_>) -> anyhow::Result<DriverOutcome> {
        Ok(super::run(self, turn).await)
    }

    async fn observe(&self, attempt: &AttemptRecord) -> Option<DriverOutcome> {
        super::observe(self, attempt).await
    }
}
