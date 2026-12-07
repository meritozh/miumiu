//! Durable per-session admission. A queue entry belongs to one turn or native model request.
use crate::{
    harness::HarnessSelection,
    llm::types::{content_parts_text, ChatContentPart},
    runtime::{
        chat_requests::{self, ChatRequestReceipt, HumanInputReceipt},
        run::RunContext,
    },
};
use anyhow::{ensure, Context, Result};
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};

pub(crate) const NS: &str = "runtime.harness_inbox_v1";
const CAPACITY: usize = 64;
const STEP_INPUT_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    #[default]
    Followup,
    Steer,
    Inject,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Delivery {
    Pending,
    Turn { run_id: String },
    Step { run_id: String, step: u64 },
    Withdrawn,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputReceipt {
    pub session_id: String,
    pub message_id: String,
    pub request_id: String,
    pub sequence: u64,
    pub kind: InputKind,
    pub delivery: Delivery,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct InputEnvelope {
    pub receipt: InputReceipt,
    pub admission: ChatRequestReceipt,
    pub canonical: Vec<ChatContentPart>,
    pub model: Vec<ChatContentPart>,
    pub selection: HarnessSelection,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SessionQueue {
    last: u64,
    started: Option<ChatRequestReceipt>,
    queue: Vec<InputReceipt>,
}

fn hash(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex().to_string()
}
fn id_key(s: &str, id: &str) -> String {
    format!("input/{}/{}", hash(s), hash(id))
}
fn queue_key(s: &str) -> String {
    format!("queue/{}", hash(s))
}
fn projection_key(r: &InputReceipt) -> String {
    format!("project/{}/{:020}", hash(&r.session_id), r.sequence)
}
fn put(key: String, value: impl Serialize, rev: u64) -> Result<NamespacedStateMutation> {
    Ok(NamespacedStateMutation::new(
        NS,
        StateMutation::Put {
            key: key.into_bytes(),
            value: serde_json::to_value(value)?,
            expected_revision: Some(rev),
        },
    ))
}
fn read(state: &StateStore, session: &str, id: &str) -> Result<Option<(InputEnvelope, u64)>> {
    state
        .get(NS, id_key(session, id))?
        .map(|e| Ok((serde_json::from_value(e.value)?, e.revision)))
        .transpose()
}
fn read_queue(state: &StateStore, session: &str) -> Result<(SessionQueue, u64)> {
    Ok(state
        .get(NS, queue_key(session))?
        .map(|e| Ok::<_, anyhow::Error>((serde_json::from_value(e.value)?, e.revision)))
        .transpose()?
        .unwrap_or_default())
}
fn cas<T>(mut op: impl FnMut() -> Result<T>, busy: &str) -> Result<T> {
    for _ in 0..32 {
        match op() {
            Err(e)
                if matches!(
                    e.downcast_ref::<mmdb::core::Error>(),
                    Some(mmdb::core::Error::StateRevisionConflict { .. })
                ) =>
            {
                continue
            }
            other => return other,
        }
    }
    anyhow::bail!("{busy}")
}

pub(crate) fn receipt(state: &StateStore, session: &str, id: &str) -> Result<Option<InputReceipt>> {
    Ok(read(state, session, id)?.map(|(r, _)| r.receipt))
}
pub(crate) fn replay(
    state: &StateStore,
    session: &str,
    id: &str,
    digest: &str,
) -> Result<Option<InputReceipt>> {
    let Some((row, _)) = read(state, session, id)? else {
        return Ok(None);
    };
    ensure!(
        row.admission.content_digest == digest,
        "idempotency_conflict"
    );
    state.confirm_durable()?;
    Ok(Some(row.receipt))
}
pub(crate) fn digest(
    kind: InputKind,
    canonical: &[ChatContentPart],
    model: &[ChatContentPart],
    selection: &HarnessSelection,
) -> Result<String> {
    let value = chat_requests::submission_digest(canonical, model, selection)?;
    Ok(if kind == InputKind::Followup {
        value
    } else {
        hash(&serde_json::to_string(&(kind, value))?)
    })
}

pub(crate) struct Admission {
    pub record: InputEnvelope,
    pub fresh: bool,
}

pub(crate) fn enqueue(
    _origin: crate::daemon::HumanMessageOrigin,
    state: &StateStore,
    kind: InputKind,
    admission: ChatRequestReceipt,
    canonical: Vec<ChatContentPart>,
    model: Vec<ChatContentPart>,
    selection: HarnessSelection,
) -> Result<Admission> {
    ensure!(
        !admission.message_id.is_empty()
            && admission.message_id.len() <= 128
            && !admission.message_id.chars().any(char::is_control),
        "invalid messageId"
    );
    if kind != InputKind::Followup {
        ensure!(
            selection.is_default(),
            "steer and inject use the current native profile"
        );
        ensure!(
            matches!(canonical.as_slice(), [ChatContentPart::Text { .. }])
                && matches!(model.as_slice(), [ChatContentPart::Text { .. }])
                && content_parts_text(&canonical) == content_parts_text(&model)
                && content_parts_text(&model).len() <= STEP_INPUT_BYTES,
            "step inputs must be identical bounded plain text in canonical and model content"
        );
    }
    let session = &admission.session_id;
    ensure!(
        admission.run.thread_id == *session && !admission.request_id.is_empty(),
        "invalid human admission"
    );
    cas(
        || {
            if let Some((row, _)) = read(state, session, &admission.message_id)? {
                ensure!(
                    row.admission.content_digest == admission.content_digest,
                    "idempotency_conflict"
                );
                state.confirm_durable()?;
                return Ok(Admission {
                    record: row,
                    fresh: false,
                });
            }
            let (mut q, rev) = read_queue(state, session)?;
            ensure!(q.queue.len() < CAPACITY, "session input queue full");
            let sequence = q.last.checked_add(1).context("input sequence exhausted")?;
            let record = InputEnvelope {
                receipt: InputReceipt {
                    session_id: session.clone(),
                    message_id: admission.message_id.clone(),
                    request_id: admission.request_id.clone(),
                    sequence,
                    kind,
                    delivery: Delivery::Pending,
                },
                admission: admission.clone(),
                canonical: canonical.clone(),
                model: model.clone(),
                selection: selection.clone(),
            };
            q.last = sequence;
            q.queue.push(record.receipt.clone());
            let mut writes = vec![
                put(queue_key(session), &q, rev)?,
                put(id_key(session, &admission.message_id), &record, 0)?,
            ];
            if kind == InputKind::Followup {
                writes.extend(chat_requests::receipt_mutations(state, &admission)?);
            }
            state.apply_namespaced(writes)?;
            Ok(Admission {
                record,
                fresh: true,
            })
        },
        "input queue changed repeatedly",
    )
}

pub(crate) fn latest_started(
    state: &StateStore,
    session: &str,
) -> Result<Option<ChatRequestReceipt>> {
    Ok(read_queue(state, session)?.0.started)
}

pub(crate) enum Claim {
    Wait,
    Delivered,
    Withdrawn,
    Start(HumanInputReceipt),
}

/// The caller holds the session execution lock; only the oldest wake-capable input claims a turn.
pub(crate) fn claim_turn(state: Arc<StateStore>, input: &InputEnvelope) -> Result<Claim> {
    cas(
        || {
            let r = &input.receipt;
            let (mut row, rev) = read(&state, &r.session_id, &r.message_id)?.context("input lost")?;
            if row.receipt.delivery == Delivery::Withdrawn {
                return Ok(Claim::Withdrawn);
            }
            if row.receipt.delivery != Delivery::Pending {
                return Ok(Claim::Delivered);
            }
            let (mut q, q_rev) = read_queue(&state, &r.session_id)?;
            let Some(pos) = q
                .queue
                .iter()
                .position(|p| p.delivery == Delivery::Pending && p.kind != InputKind::Inject)
            else {
                return Ok(Claim::Wait);
            };
            if q.queue[pos].message_id != r.message_id {
                return Ok(Claim::Wait);
            }
            row.receipt.delivery = Delivery::Turn {
                run_id: row.admission.run.run_id.clone(),
            };
            q.queue[pos].delivery = row.receipt.delivery.clone();
            q.started = Some(row.admission.clone());
            let mut writes = vec![
                put(id_key(&r.session_id, &r.message_id), &row, rev)?,
                put(queue_key(&r.session_id), &q, q_rev)?,
            ];
            if r.kind != InputKind::Followup
                && chat_requests::lookup(
                    &state,
                    &r.session_id,
                    &r.message_id,
                    &row.admission.content_digest,
                )?
                .is_none()
            {
                writes.extend(chat_requests::receipt_mutations(&state, &row.admission)?);
            }
            state.apply_namespaced(writes)?;
            Ok(Claim::Start(chat_requests::admitted(
                state.clone(),
                row.admission,
            )))
        },
        "input turn claim changed repeatedly",
    )
}

pub(crate) struct StepBatch {
    queue_key: String,
    queue: SessionQueue,
    queue_rev: u64,
    records: Vec<(InputEnvelope, u64)>,
    pub step: u64,
}
impl StepBatch {
    pub fn select(state: &StateStore, session: &str, step: u64) -> Result<Self> {
        let (queue, queue_rev) = read_queue(state, session)?;
        let mut records = Vec::new();
        let mut bytes = 0;
        for p in queue
            .queue
            .iter()
            .filter(|p| p.kind != InputKind::Followup && p.delivery == Delivery::Pending)
            .take(8)
        {
            let (row, rev) =
                read(state, session, &p.message_id)?.context("queued step input missing")?;
            if row.receipt.delivery != Delivery::Pending {
                continue;
            }
            bytes += content_parts_text(&row.model).len();
            if bytes > STEP_INPUT_BYTES {
                break;
            }
            records.push((row, rev));
        }
        Ok(Self {
            queue_key: queue_key(session),
            queue,
            queue_rev,
            records,
            step,
        })
    }
    pub fn rows(&self) -> impl Iterator<Item = &InputEnvelope> {
        self.records.iter().map(|(row, _)| row)
    }
    pub fn truncate(&mut self, len: usize) {
        self.records.truncate(len);
    }
    pub fn mutations(&self, run: &RunContext) -> Result<Vec<NamespacedStateMutation>> {
        if self.records.is_empty() {
            return Ok(vec![]);
        }
        let mut claimed = BTreeSet::new();
        let mut writes = Vec::with_capacity(self.records.len() * 2 + 1);
        for (item, rev) in &self.records {
            let mut item = item.clone();
            item.receipt.delivery = Delivery::Step {
                run_id: run.run_id.clone(),
                step: self.step,
            };
            let r = &item.receipt;
            ensure!(r.session_id == run.thread_id, "step crosses session");
            claimed.insert(r.sequence);
            writes.push(put(id_key(&r.session_id, &r.message_id), &item, *rev)?);
            writes.push(put(
                projection_key(r),
                Projection::new(run, r, &item.canonical),
                0,
            )?);
        }
        let mut next = self.queue.clone();
        next.queue.retain(|p| !claimed.contains(&p.sequence));
        writes.push(put(self.queue_key.clone(), &next, self.queue_rev)?);
        Ok(writes)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Projection {
    pub run: RunContext,
    pub input: InputReceipt,
    pub text: String,
}
impl Projection {
    pub(crate) fn new(run: &RunContext, input: &InputReceipt, parts: &[ChatContentPart]) -> Self {
        Self {
            run: run.clone(),
            input: input.clone(),
            text: content_parts_text(parts),
        }
    }
    pub(crate) fn event_id(&self) -> String {
        format!("{}:input:{}", self.run.run_id, self.input.sequence)
    }
}

pub(crate) fn clear_payload(state: &StateStore, r: &InputReceipt) -> Result<()> {
    cas(
        || {
            let Some((mut row, rev)) = read(state, &r.session_id, &r.message_id)? else {
                return Ok(());
            };
            if row.model.is_empty() && row.canonical.is_empty() {
                return Ok(());
            }
            row.model.clear();
            row.canonical.clear();
            state.apply_namespaced(vec![put(id_key(&r.session_id, &r.message_id), &row, rev)?])?;
            Ok(())
        },
        "input payload changed repeatedly",
    )
}

pub(crate) fn projected(state: &StateStore, r: &InputReceipt) -> Result<()> {
    clear_payload(state, r)?;
    let key = projection_key(r);
    if let Some(entry) = state.get(NS, &key)? {
        state.apply_namespaced(vec![NamespacedStateMutation::new(
            NS,
            StateMutation::Delete {
                key: key.into_bytes(),
                expected_revision: Some(entry.revision),
            },
        )])?;
    }
    Ok(())
}

pub(crate) fn pending_page(
    state: &StateStore,
    after: Option<&[u8]>,
) -> Result<(Vec<InputEnvelope>, Option<Vec<u8>>)> {
    let page = state.scan_page_after(NS, "queue/", after, 32, 128)?;
    let mut rows = Vec::new();
    for e in page.entries {
        let q: SessionQueue = serde_json::from_value(e.value)?;
        for r in q.queue.into_iter().filter(|r| r.kind != InputKind::Inject) {
            if let Some((row, _)) = read(state, &r.session_id, &r.message_id)? {
                rows.push(row);
            }
        }
    }
    Ok((rows, page.next_after))
}

pub(crate) fn withdraw(state: &StateStore, session: &str, request: &str) -> Result<bool> {
    cas(
        || {
            let (mut q, q_rev) = read_queue(state, session)?;
            let Some(pos) = q.queue.iter().position(|r| r.request_id == request) else {
                return Ok(false);
            };
            let msg_id = q.queue[pos].message_id.clone();
            let (mut row, rev) = read(state, session, &msg_id)?.context("missing pending input")?;
            if row.receipt.delivery != Delivery::Pending {
                return Ok(false);
            }
            row.receipt.delivery = Delivery::Withdrawn;
            row.model.clear();
            row.canonical.clear();
            q.queue.remove(pos);
            state.apply_namespaced(vec![
                put(id_key(session, &msg_id), &row, rev)?,
                put(queue_key(session), &q, q_rev)?,
            ])?;
            Ok(true)
        },
        "input withdrawal changed repeatedly",
    )
}

pub(crate) fn projection_page(
    state: &StateStore,
    after: Option<&[u8]>,
) -> Result<(Vec<Projection>, Option<Vec<u8>>)> {
    let page = state.scan_page_after(NS, "project/", after, 32, 128)?;
    Ok((
        page.entries
            .into_iter()
            .map(|e| serde_json::from_value(e.value))
            .collect::<Result<_, _>>()?,
        page.next_after,
    ))
}

pub(crate) fn entered_run(state: &StateStore, session: &str, message_id: &str) -> Result<()> {
    cas(
        || {
            let Some(r) = receipt(state, session, message_id)? else {
                return Ok(());
            };
            let (mut q, q_rev) = read_queue(state, session)?;
            if let Some(pos) = q.queue.iter().position(|p| p.message_id == message_id) {
                ensure!(
                    matches!(r.delivery, Delivery::Turn { .. }),
                    "unclaimed turn start"
                );
                q.queue.remove(pos);
                state.apply_namespaced(vec![put(queue_key(session), &q, q_rev)?])?;
            }
            Ok(())
        },
        "input run entry changed repeatedly",
    )
}

/// Called before opening daemon ingress; only claims without a created Run return to pending.
pub(crate) fn recover_claim(
    state: &StateStore,
    row: &InputEnvelope,
    run_exists: bool,
) -> Result<()> {
    let r = &row.receipt;
    if !matches!(r.delivery, Delivery::Turn { .. }) {
        return Ok(());
    }
    if run_exists {
        return entered_run(state, &r.session_id, &r.message_id);
    }
    cas(
        || {
            let (mut q, q_rev) = read_queue(state, &r.session_id)?;
            let pos = q
                .queue
                .iter()
                .position(|p| p.sequence == r.sequence)
                .context("claim lacks its admission slot")?;
            let (mut current, rev) =
                read(state, &r.session_id, &r.message_id)?.context("claim lacks its input")?;
            ensure!(
                current.receipt.delivery == r.delivery,
                "claim changed during recovery"
            );
            current.receipt.delivery = Delivery::Pending;
            q.queue[pos].delivery = Delivery::Pending;
            state.apply_namespaced(vec![
                put(queue_key(&r.session_id), &q, q_rev)?,
                put(id_key(&r.session_id, &r.message_id), &current, rev)?,
            ])?;
            Ok(())
        },
        "input recovery changed repeatedly",
    )
}
