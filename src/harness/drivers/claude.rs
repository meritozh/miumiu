use super::{
    process::{command, Connection, SETUP_TIMEOUT},
    *,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use tokio::time::{timeout, timeout_at, Instant};
use uuid::Uuid;

pub(super) const VERSION: &str = "claude-agent-sdk/0.3.322";
const ADAPTER: &str = include_str!("claude-sdk/adapter.mjs");

fn sdk_root() -> Result<PathBuf> {
    let path = std::env::var_os("MIUMIU_CLAUDE_SDK_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/harness/drivers/claude-sdk")
        });
    ensure!(path.is_absolute(), "Claude SDK directory must be absolute");
    ensure!(
        path.join("node_modules/@anthropic-ai/claude-agent-sdk/package.json")
            .is_file(),
        "pinned @anthropic-ai/claude-agent-sdk 0.3.322 is not installed in the adapter directory"
    );
    path.canonicalize()
        .context("Claude SDK directory unavailable")
}
struct Session {
    wire: Connection,
    session: String,
    turn: String,
    fingerprint: String,
}
impl Session {
    async fn open(state: &NativeState, resume: Option<&NativeBinding>) -> Result<Self> {
        let sdk = sdk_root()?;
        let node = std::env::var_os("PATH")
            .and_then(|p| {
                std::env::split_paths(&p)
                    .filter(|d| d.is_absolute())
                    .map(|p| p.join("node"))
                    .find(|p| p.is_file())
            })
            .context("Node.js executable unavailable")?
            .canonicalize()?;
        let key = std::env::var("ANTHROPIC_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .context("Claude SDK read-only profile requires ANTHROPIC_API_KEY")?;
        let fingerprint = hash(serde_json::to_vec(&(
            VERSION,
            hash(ADAPTER),
            &sdk,
            &node,
            hash(&key),
        ))?);
        let mut cmd = command(&node, &state.cwd);
        cmd.env("HOME", &state.root)
            .env("CLAUDE_CONFIG_DIR", state.root.join("claude"))
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("ANTHROPIC_API_KEY", key)
            .args(["--input-type=module", "--eval", ADAPTER])
            .arg(&sdk);
        let mut wire = Connection::spawn(cmd)?;
        let session = resume
            .map(|b| b.thread_id.clone())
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
            ready["kind"] == "ready" && ready["sdk"] == "0.3.322" && ready["cli"] == "2.1.322",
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
pub(super) async fn probe(state: &NativeState) -> Result<String> {
    let mut session = Session::open(state, None).await?;
    session.wire.close().await;
    Ok(session.fingerprint)
}

pub(super) async fn run(
    state: &NativeState,
    checkout: &Checkout,
    req: &ExternalStart,
    stop: CancellationToken,
    events: mpsc::Sender<ExternalEvent>,
) -> ExternalOutcome {
    let mut peer = match Session::open(state, req.resume.as_ref()).await {
        Ok(p) => p,
        Err(e) => {
            return ExternalOutcome::NotStarted {
                reason: e.to_string(),
            }
        }
    };
    let binding = NativeBinding {
        thread_id: peer.session.clone(),
        turn_id: peer.turn.clone(),
        storage_id: state.id.clone(),
        profile_rev: req.profile_rev.clone(),
    };
    let result = if ExternalDriver::ClaudeCode
        .revision(checkout, &peer.fingerprint)
        .ok()
        .as_ref()
        != Some(&req.profile_rev)
    {
        Ok(ExternalOutcome::NotStarted {
            reason: "Claude profile changed after selection".into(),
        })
    } else if stop.is_cancelled() {
        Ok(ExternalOutcome::Cancelled)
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
    result.unwrap_or_else(|e| ExternalOutcome::NeedsReconciliation {
        reason: e.to_string(),
    })
}

async fn drive(
    wire: &mut Connection,
    binding: &NativeBinding,
    prompt: &str,
    checkout: &Checkout,
    stop: &CancellationToken,
    events: mpsc::Sender<ExternalEvent>,
) -> Result<ExternalOutcome> {
    wire.send(
        &json!({"kind":"start","session":binding.thread_id,"turn":binding.turn_id,"prompt":prompt}),
    )
    .await?;
    let mut accepted = false;
    let mut reads = ReviewReads::new(checkout);
    let mut stop_deadline = None;
    let mut receipt_deadline = Some(Instant::now() + SETUP_TIMEOUT);
    loop {
        if stop.is_cancelled() && stop_deadline.is_none() {
            wire.send(
                &json!({"kind":"interrupt","session":binding.thread_id,"turn":binding.turn_id}),
            )
            .await?;
            stop_deadline = Some(Instant::now() + Duration::from_secs(10));
        }
        let frame = async {
            if let Some(deadline) = stop_deadline.or(receipt_deadline) {
                timeout_at(deadline, wire.recv())
                    .await
                    .context("Claude SDK outcome unknown")?
            } else {
                wire.recv().await
            }
        };
        let msg = tokio::select! {
            biased;
            _=stop.cancelled(),if stop_deadline.is_none()=>continue,
            m=frame=>m?,
        };
        ensure!(
            msg["session"] == binding.thread_id && msg["turn"] == binding.turn_id,
            "Claude returned no bound outcome"
        );
        match msg["kind"].as_str() {
            Some("accepted") if !accepted => {
                accepted = true;
                receipt_deadline = None;
                events
                    .send(ExternalEvent::Accepted {
                        binding: binding.clone(),
                    })
                    .await
                    .context("attempt event sink closed")?;
            }
            Some("read") => {
                let read = if accepted && !stop.is_cancelled() {
                    reads
                        .tool(msg["tool"].as_str().unwrap_or(""), &msg["args"], &events)
                        .await
                } else {
                    Err(anyhow::anyhow!("attempt cannot read"))
                };
                let ok = read.is_ok() && !stop.is_cancelled();
                let text = match read {
                    Ok(v) if ok => serde_json::to_string(&v)?,
                    Err(e) => e.to_string(),
                    _ => "attempt stopping".into(),
                };
                wire.send(&json!({"kind":"read_result","id":msg["id"],"ok":ok,"text":text}))
                    .await?;
            }
            Some("progress") if accepted => {
                if let Some(s) = msg["text"].as_str() {
                    events
                        .send(ExternalEvent::Progress { text: s.into() })
                        .await
                        .context("attempt event sink closed")?;
                }
            }
            Some("result") if accepted => {
                if let (Some(input_tokens), Some(output_tokens)) =
                    (msg["input_tokens"].as_u64(), msg["output_tokens"].as_u64())
                {
                    events
                        .send(ExternalEvent::Usage {
                            input_tokens,
                            output_tokens,
                        })
                        .await
                        .context("attempt event sink closed")?;
                }
                return outcome(&msg, binding);
            }
            _ => anyhow::bail!("unexpected Claude adapter event"),
        }
    }
}

fn outcome(msg: &Value, binding: &NativeBinding) -> Result<ExternalOutcome> {
    ensure!(
        msg["kind"] == "result"
            && msg["session"] == binding.thread_id
            && msg["turn"] == binding.turn_id
            && msg["result_id"]
                .as_str()
                .is_some_and(|s| Uuid::parse_str(s).is_ok()),
        "Claude terminal receipt mismatch"
    );
    Ok(match msg["status"].as_str() {
        Some("completed") => ExternalOutcome::Completed {
            text: terminal_text(msg["text"].as_str().context("missing Claude report")?)?,
            binding: binding.clone(),
        },
        Some("cancelled") => ExternalOutcome::Cancelled,
        Some("failed") => ExternalOutcome::Failed {
            reason: "Claude SDK reported a failed request".into(),
        },
        _ => ExternalOutcome::NeedsReconciliation {
            reason: "Claude SDK terminal reason unknown".into(),
        },
    })
}
pub(super) async fn observe(
    state: &NativeState,
    binding: &NativeBinding,
) -> Result<ExternalObservation> {
    let turn = Uuid::parse_str(&binding.turn_id)?;
    let path = state.root.join(format!("receipt-{turn}.json"));
    let file = tokio::fs::File::open(path).await?;
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    file.take(4 * 1024 * 1024 + 1).read_to_end(&mut buf).await?;
    ensure!(buf.len() <= 4 * 1024 * 1024, "oversized Claude receipt");
    Ok(ExternalObservation::Finished(outcome(
        &serde_json::from_slice(&buf)?,
        binding,
    )?))
}
