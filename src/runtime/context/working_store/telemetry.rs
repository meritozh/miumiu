//! A dispatch starts with a durable in-flight record. On crash that record
//! stays explicitly unresolved. Dropping the guard queues an interruption;
//! the plugin drains accepted receipts on unload. No request text is stored.
use super::*;
use serde_json::Value;
use std::{
    io::{self, Write},
    sync::{
        mpsc::{SyncSender, TrySendError},
        Mutex,
    },
    thread::JoinHandle,
    time::Instant,
};

const DISPATCH_NS: &str = "miumiu.dispatch-observations.v1";
const KEEP: u64 = 32;
const CANDIDATE_MAX_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProductionRequest {
    pub system_digest: String,
    pub tools_digest: String,
    pub history_digest: String,
    pub stable_prefix_digest: String,
    pub estimated_tokens: u64,
    pub input_budget: usize,
    system_tool_bytes: usize,
}

struct Fingerprint {
    hash: blake3::Hasher,
    bytes: usize,
}
impl Write for Fingerprint {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.hash.update(bytes);
        self.bytes = self.bytes.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn segment(value: &(impl Serialize + ?Sized)) -> Result<(String, usize)> {
    let mut stream = Fingerprint {
        hash: blake3::Hasher::new(),
        bytes: 0,
    };
    serde_json::to_writer(&mut stream, value)?;
    Ok((stream.hash.finalize().to_hex().to_string(), stream.bytes))
}

impl ProductionRequest {
    /// Accounts for the same framing as the host window budget; no provider
    /// claim is inferred from the estimate. Only fingerprints leave this call.
    pub fn capture<H: Serialize, T: Serialize>(
        system: Option<&str>,
        history: &[H],
        tools: &[T],
        input_budget: usize,
    ) -> Result<Self> {
        let (system_digest, _) = segment(&system)?;
        let (tools_digest, tool_bytes) = segment(tools)?;
        let (history_digest, history_bytes) = segment(history)?;
        let (stable_prefix_digest, _) = segment(&(&system_digest, &tools_digest))?;
        let system_tool_bytes = tool_bytes.saturating_add(system.unwrap_or_default().len());
        Ok(Self {
            system_digest,
            tools_digest,
            history_digest,
            stable_prefix_digest,
            estimated_tokens: cost(system_tool_bytes, history_bytes, history.len()),
            input_budget,
            system_tool_bytes,
        })
    }
}
fn cost(prefix: usize, body: usize, messages: usize) -> u64 {
    crate::runtime::context::window_budget::estimate_window_tokens(prefix, body, messages) as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShadowCandidate {
    pub revision: u64,
    pub manifest_digest: String,
    pub estimated_tokens: u64,
    pub delta_tokens: i64,
    pub fits_input_budget: bool,
    pub sources: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    InFlight,
    OutcomeUnknown,
    Succeeded,
    Failed,
    Cancelled,
    BudgetExceeded,
    Interrupted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DispatchRecord {
    pub schema: u32,
    pub sequence: u64,
    pub iteration: u64,
    #[serde(default)]
    generation: Option<mmdb::native_memory::OperationId>,
    pub production: ProductionRequest,
    pub consecutive_prefix_stable: Option<bool>,
    pub candidate: Option<ShadowCandidate>,
    pub candidate_state: CandidateState,
    pub status: DispatchStatus,
    pub ttft_ms: Option<u64>,
    pub latency_ms: Option<u64>,
    pub provider_usage: Option<std::collections::BTreeMap<String, u64>>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateState {
    Disabled,
    Missing,
    Unavailable,
    Projected,
}

/// The candidate uses the same prefix plus a single compact, ref-based working
/// message. Source text is never written to operational state or telemetry.
fn project<M: Serialize>(
    b: &Backing,
    access: &ContextAccess,
    snap: &RunSnapshot,
    req: &ProductionRequest,
    user_message: impl Fn(String) -> M,
) -> Result<ShadowCandidate> {
    let ctx = b.db.context(access.clone())?;
    let resolved = resolve(b, access, snap.clone())?;
    let summary = resolved.confirmed_checkpoint;
    let data = serde_json::json!({
        "goal":snap.goal, "constraints":snap.constraints, "request":snap.original,
        "checkpoint":snap.checkpoint, "confirmed_summary":summary,
        "progress_and_sources":snap.recent, "selected_sources":snap.selected_sources, "omitted_sources":snap.omitted_sources,
    });
    let payload = serde_json::to_string(&data)?;
    ensure!(
        payload.len() <= CANDIDATE_MAX_BYTES,
        "shadow projection exceeds its byte budget"
    );
    // Match the rig user text serialization used by the production adapter.
    // The text is a candidate for one user message only; it is never sent.
    let message = [user_message(payload)];
    let (manifest_digest, bytes) = segment(&message)?;
    ctx.validate_current(&snap.pins(), Some(mmdb::now_ms()))?;
    let estimated_tokens = cost(req.system_tool_bytes, bytes, 1);
    Ok(ShadowCandidate {
        revision: snap.revision,
        manifest_digest,
        estimated_tokens,
        delta_tokens: (i128::from(estimated_tokens) - i128::from(req.estimated_tokens))
            .clamp(i64::MIN.into(), i64::MAX.into()) as i64,
        fits_input_budget: estimated_tokens <= req.input_budget as u64,
        sources: snap.pins().len(),
    })
}

impl WorkingContext {
    pub fn observe<M: Serialize>(
        &self,
        access: ContextAccess,
        iteration: u64,
        mut production: ProductionRequest,
        user_message: impl Fn(String) -> M,
    ) -> Result<DispatchObservation> {
        self.with(|b| {
            let key = identity(b, &access)?;
            // Fingerprints in a local ledger must not be a dictionary oracle
            // for prompt text. Use the native store's per-era keyed hash.
            let keyed = |s: &str| -> Result<String> {
                Ok(blake3::Hash::from(
                    b.db.operational_fingerprint("working-context-dispatch", s.as_bytes())?,
                )
                .to_hex()
                .to_string())
            };
            production.system_digest = keyed(&production.system_digest)?;
            production.history_digest = keyed(&production.history_digest)?;
            production.tools_digest = keyed(&production.tools_digest)?;
            production.stable_prefix_digest = keyed(&production.stable_prefix_digest)?;
            let (candidate, candidate_state) = if self.shadow {
                match load(b, &access, None).and_then(|s| {
                    s.map(|s| project(b, &access, &s, &production, &user_message))
                        .transpose()
                }) {
                    Ok(Some(mut c)) => {
                        c.manifest_digest = keyed(&c.manifest_digest)?;
                        (Some(c), CandidateState::Projected)
                    }
                    Ok(None) => (None, CandidateState::Missing),
                    Err(e) => {
                        tracing::debug!(error=%e,"shadow candidate unavailable");
                        (None, CandidateState::Unavailable)
                    }
                }
            } else {
                (None, CandidateState::Disabled)
            };
            let head_key = format!("{key}/head");
            for _ in 0..8 {
                let head = b.state.get(DISPATCH_NS, &head_key)?;
                let previous = head
                    .as_ref()
                    .map(|h| serde_json::from_value::<Head>(h.value.clone()))
                    .transpose()?;
                let Some(sequence) = previous.as_ref().map_or(0, |h| h.sequence).checked_add(1)
                else {
                    anyhow::bail!("dispatch sequence exhausted")
                };
                let record = DispatchRecord {
                    schema: SCHEMA,
                    sequence,
                    iteration,
                    generation: Some(self.generation),
                    consecutive_prefix_stable: previous
                        .as_ref()
                        .map(|h| h.prefix == production.stable_prefix_digest),
                    production: production.clone(),
                    candidate: candidate.clone(),
                    candidate_state,
                    status: DispatchStatus::InFlight,
                    ttft_ms: None,
                    latency_ms: None,
                    provider_usage: None,
                };
                let slot = format!("{key}/slot/{}", sequence % KEEP);
                let before = b.state.get(DISPATCH_NS, &slot)?.map_or(0, |e| e.revision);
                let writes = vec![
                    StateMutation::Put {
                        key: head_key.as_bytes().to_vec(),
                        value: serde_json::to_value(Head {
                            sequence,
                            prefix: production.stable_prefix_digest.clone(),
                        })?,
                        expected_revision: Some(head.as_ref().map_or(0, |h| h.revision)),
                    },
                    StateMutation::Put {
                        key: slot.as_bytes().to_vec(),
                        value: serde_json::to_value(&record)?,
                        expected_revision: Some(before),
                    },
                ];
                match b.state.apply(DISPATCH_NS, writes) {
                    Ok(()) => {
                        return Ok(DispatchObservation {
                            record: Some(Finish {
                                slot,
                                revision: before + 1,
                                record,
                            }),
                            writer: self.observe.tx.clone(),
                            trace: self.trace.clone(),
                            started: Instant::now(),
                        })
                    }
                    Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            anyhow::bail!("dispatch sequence contention")
        })
    }

    /// Bounded recent dispatch metadata ordered by assigned start sequence.
    pub fn recent_dispatches(&self, access: ContextAccess) -> Result<Vec<DispatchRecord>> {
        self.with(|b| {
            let key = identity(b, &access)?;
            let mut rows = b
                .state
                .scan_prefix(DISPATCH_NS, format!("{key}/slot/"), KEEP as usize)?
                .into_iter()
                .map(|e| serde_json::from_value::<DispatchRecord>(e.value))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            ensure!(
                rows.iter().all(|r| r.schema == SCHEMA),
                "unsupported dispatch schema"
            );
            for row in &mut rows {
                if row.status == DispatchStatus::InFlight && row.generation != Some(self.generation)
                {
                    row.status = DispatchStatus::OutcomeUnknown;
                }
            }
            rows.sort_by_key(|r| r.sequence);
            Ok(rows)
        })
    }
}
#[derive(Serialize, Deserialize)]
struct Head {
    sequence: u64,
    prefix: String,
}
struct Finish {
    slot: String,
    revision: u64,
    record: DispatchRecord,
}
enum Job {
    Finish(Box<Finish>),
    Stop,
}

pub struct DispatchObservation {
    trace: Arc<dyn miumiu_contracts::log::DispatchTrace>,
    record: Option<Finish>,
    writer: SyncSender<Job>,
    started: Instant,
}
impl DispatchObservation {
    pub fn mark_first_token(&mut self) {
        if let Some(job) = self.record.as_mut() {
            job.record
                .ttft_ms
                .get_or_insert_with(|| self.started.elapsed().as_millis() as u64);
        }
    }
    pub fn finish(mut self, status: DispatchStatus, provider_usage: Option<Value>) {
        self.submit(status, provider_usage);
    }
    fn submit(&mut self, status: DispatchStatus, usage: Option<Value>) {
        let Some(mut job) = self.record.take() else {
            return;
        };
        job.record.status = status;
        job.record.latency_ms = Some(self.started.elapsed().as_millis() as u64);
        job.record.provider_usage = usage.and_then(|u| {
            let obj = u.as_object()?;
            let mut fields = std::collections::BTreeMap::new();
            for k in [
                "input_tokens",
                "output_tokens",
                "total_tokens",
                "cached_input_tokens",
                "cache_write_tokens",
                "cache_creation_input_tokens",
                "reasoning_tokens",
            ] {
                if let Some(n) = obj.get(k).and_then(Value::as_u64) {
                    fields.insert(k.to_owned(), n);
                }
            }
            (!fields.is_empty()).then_some(fields)
        });
        let tokens = |key: &str| {
            job.record
                .provider_usage
                .as_ref()
                .and_then(|usage| usage.get(key))
                .copied()
        };
        self.trace
            .model_iteration(miumiu_contracts::log::DispatchOutcome {
                iteration: job.record.iteration,
                status: match status {
                    DispatchStatus::Succeeded => "succeeded",
                    DispatchStatus::Cancelled => "cancelled",
                    DispatchStatus::Interrupted => "interrupted",
                    DispatchStatus::BudgetExceeded => "budget_exceeded",
                    DispatchStatus::Failed => "failed",
                    DispatchStatus::OutcomeUnknown => "outcome_unknown",
                    DispatchStatus::InFlight => "in_flight",
                },
                ttft_ms: job.record.ttft_ms,
                latency_ms: job.record.latency_ms,
                input_tokens: tokens("input_tokens"),
                output_tokens: tokens("output_tokens"),
                cached_input_tokens: tokens("cached_input_tokens"),
                shadow_delta_tokens: job.record.candidate.as_ref().map(|c| c.delta_tokens),
            });
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
            self.writer.try_send(Job::Finish(Box::new(job)))
        {
            tracing::warn!("dispatch outcome queue unavailable; durable in-flight observation remains unresolved");
        }
    }
}
impl Drop for DispatchObservation {
    fn drop(&mut self) {
        self.submit(DispatchStatus::Interrupted, None);
    }
}

pub(super) struct Writer {
    tx: SyncSender<Job>,
    thread: Mutex<Option<JoinHandle<()>>>,
}
impl Writer {
    pub(super) fn new(state: Arc<StateStore>) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        let thread = std::thread::Builder::new()
            .name("working-context-observations".into())
            .spawn(move || {
                while let Ok(Job::Finish(f)) = rx.recv() {
                    let result = (|| -> Result<()> {
                        let mutation = StateMutation::Put {
                            key: f.slot.into_bytes(),
                            value: serde_json::to_value(f.record)?,
                            expected_revision: Some(f.revision),
                        };
                        match state.apply(DISPATCH_NS, vec![mutation]) {
                            Ok(()) | Err(mmdb::core::Error::StateRevisionConflict { .. }) => Ok(()), // slot already reassigned
                            Err(e) => Err(e.into()),
                        }
                    })();
                    if let Err(e) = result {
                        tracing::warn!(error=%e,"unable to persist dispatch outcome");
                    }
                }
            })?;
        Ok(Self {
            tx,
            thread: Mutex::new(Some(thread)),
        })
    }
    pub(super) fn close(&self) -> Result<()> {
        let mut join = self
            .thread
            .lock()
            .map_err(|_| anyhow::anyhow!("dispatch writer poisoned"))?;
        if let Some(handle) = join.take() {
            let _ = self.tx.send(Job::Stop);
            handle
                .join()
                .map_err(|_| anyhow::anyhow!("dispatch writer panicked"))?;
        }
        Ok(())
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
