//! Durable per-session admission. InputEnvelope owns Delivery; SessionQueue tracks pending slots.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<miumiu_core::TopicId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct InputEnvelope {
    pub receipt: InputReceipt,
    pub admission: ChatRequestReceipt,
    pub canonical: Vec<ChatContentPart>,
    pub model: Vec<ChatContentPart>,
    pub selection: HarnessSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<miumiu_core::TopicId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_item_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingSlot {
    session_id: String,
    message_id: String,
    request_id: String,
    sequence: u64,
    kind: InputKind,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SessionQueue {
    last: u64,
    started: Option<ChatRequestReceipt>,
    queue: Vec<PendingSlot>,
}

fn hash(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex().to_string()
}
fn id_key(s: &str, id: &str) -> String {
    format!("input/{}/{}", hash(s), hash(id))
}
/// Where the input `id` of session `s` is stored, for a test that has the
/// store lose or corrupt it.
#[cfg(test)]
pub(crate) fn input_key(s: &str, id: &str) -> String {
    id_key(s, id)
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

fn cas_session<T>(
    state: &StateStore,
    session: &str,
    busy: &str,
    mut op: impl FnMut(&mut SessionQueue, u64) -> Result<(Option<T>, Vec<NamespacedStateMutation>)>,
) -> Result<T> {
    cas(
        || {
            let (mut q, q_rev) = read_queue(state, session)?;
            let (done, writes) = op(&mut q, q_rev)?;
            if !writes.is_empty() {
                state.apply_namespaced(writes)?;
            }
            Ok(done.expect("op returned None with empty writes or failed contract"))
        },
        busy,
    )
}

pub(crate) fn receipt(state: &StateStore, session: &str, id: &str) -> Result<Option<InputReceipt>> {
    Ok(read(state, session, id)?.map(|(r, _)| r.receipt))
}

/// An input as its sender sent it (`sent`): the content it was enqueued
/// with, as its sender laid it out.
pub(crate) struct SentInput {
    pub receipt: InputReceipt,
    /// What the conversation records of it.
    pub canonical: Vec<ChatContentPart>,
    /// What the model is given.
    pub model: Vec<ChatContentPart>,
}

/// The input `id` of `session` as its sender sent it; `None` when the
/// session has no such input. Withdrawing an input, and the end of the turn
/// it started, clear its content.
pub(crate) fn sent(state: &StateStore, session: &str, id: &str) -> Result<Option<SentInput>> {
    Ok(read(state, session, id)?.map(|(r, _)| SentInput {
        receipt: r.receipt,
        canonical: r.canonical,
        model: r.model,
    }))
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
    ensure!(row.admission.content_digest == digest, "idempotency_conflict");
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

#[cfg(test)]
pub(crate) fn enqueue(
    _origin: crate::daemon::HumanMessageOrigin,
    state: &StateStore,
    kind: InputKind,
    admission: ChatRequestReceipt,
    canonical: Vec<ChatContentPart>,
    model: Vec<ChatContentPart>,
    selection: HarnessSelection,
) -> Result<Admission> {
    enqueue_with_anchors(_origin, state, kind, admission, canonical, model, selection, None, None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn enqueue_with_anchors(
    _origin: crate::daemon::HumanMessageOrigin,
    state: &StateStore,
    kind: InputKind,
    admission: ChatRequestReceipt,
    canonical: Vec<ChatContentPart>,
    model: Vec<ChatContentPart>,
    selection: HarnessSelection,
    topic_id: Option<miumiu_core::TopicId>,
    reply_to_item_id: Option<String>,
) -> Result<Admission> {
    ensure!(
        !admission.message_id.is_empty()
            && admission.message_id.len() <= 128
            && !admission.message_id.chars().any(char::is_control),
        "invalid messageId"
    );
    if kind != InputKind::Followup {
        ensure!(selection.is_default(), "steer and inject use the current native profile");
        ensure!(
            matches!(canonical.as_slice(), [ChatContentPart::Text { .. }])
                && matches!(model.as_slice(), [ChatContentPart::Text { .. }])
                && content_parts_text(&canonical) == content_parts_text(&model)
                && content_parts_text(&model).len() <= STEP_INPUT_BYTES,
            "step inputs must be identical bounded plain text in canonical and model content"
        );
    }
    let session = &admission.session_id;
    ensure!(admission.run.session_id == *session && !admission.request_id.is_empty(), "invalid human admission");
    let resolved_topic = topic_id.or(admission.run.topic_id);
    cas_session(state, session, "input queue changed repeatedly", |q, rev| {
        if let Some((row, _)) = read(state, session, &admission.message_id)? {
            ensure!(row.admission.content_digest == admission.content_digest, "idempotency_conflict");
            state.confirm_durable()?;
            return Ok((Some(Admission { record: row, fresh: false }), vec![]));
        }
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
                topic_id: resolved_topic,
            },
            admission: admission.clone(),
            canonical: canonical.clone(),
            model: model.clone(),
            selection: selection.clone(),
            topic_id: resolved_topic,
            reply_to_item_id: reply_to_item_id.clone(),
        };
        q.last = sequence;
        q.queue.push(PendingSlot {
            session_id: session.clone(),
            message_id: admission.message_id.clone(),
            request_id: admission.request_id.clone(),
            sequence,
            kind,
        });
        let mut writes = vec![put(queue_key(session), &*q, rev)?, put(id_key(session, &admission.message_id), &record, 0)?];
        if kind == InputKind::Followup {
            writes.extend(chat_requests::receipt_mutations(state, &admission)?);
        }
        Ok((Some(Admission { record, fresh: true }), writes))
    })
}

/// The slot of the input that starts its session's next turn: the first
/// in the queue that may start one (an inject only joins a running turn's
/// step).
fn head(q: &SessionQueue) -> Option<&PendingSlot> {
    q.queue.iter().find(|p| p.kind != InputKind::Inject)
}

/// An input that waits to start a turn of its session.
pub(crate) struct WaitingInput {
    pub receipt: InputReceipt,
    /// It heads the session's queue (`claim_turn` starts it next); the
    /// others wait behind it.
    pub heads: bool,
}

/// The inputs of `session` that wait to start a turn, in queue order: its
/// queue's followups and steers still pending.
pub(crate) fn waiting(state: &StateStore, session: &str) -> Result<Vec<WaitingInput>> {
    let (queue, _) = read_queue(state, session)?;
    let head = head(&queue).map(|p| p.message_id.as_str());
    let mut waiting = Vec::new();
    for slot in queue.queue.iter().filter(|p| p.kind != InputKind::Inject) {
        if let Some((row, _)) = read(state, session, &slot.message_id)? {
            if row.receipt.delivery == Delivery::Pending {
                waiting.push(WaitingInput { heads: head == Some(slot.message_id.as_str()), receipt: row.receipt });
            }
        }
    }
    Ok(waiting)
}

pub(crate) fn latest_started(state: &StateStore, session: &str) -> Result<Option<ChatRequestReceipt>> {
    Ok(read_queue(state, session)?.0.started)
}

pub(crate) enum Claim {
    Wait,
    Delivered,
    Withdrawn,
    /// The input is no longer stored: its session was purged.
    Lost,
    Start(HumanInputReceipt),
}

/// Starts `input` as its session's next turn once it heads the queue and its
/// caller may start a turn there now (`may_start`, which the caller decides
/// under the session's lock: a session holds one open turn at a time, and a
/// turn that waits for reconciliation or for its answer's projection holds
/// it after its call returned). Until then the input waits; one withdrawn or
/// delivered meanwhile reads so either way, as does one purged with its
/// session.
pub(crate) fn claim_turn(state: Arc<StateStore>, input: &InputEnvelope, may_start: bool) -> Result<Claim> {
    let r = &input.receipt;
    cas_session(&state, &r.session_id, "input turn claim changed repeatedly", |q, q_rev| {
        let Some((mut row, rev)) = read(&state, &r.session_id, &r.message_id)? else {
            return Ok((Some(Claim::Lost), vec![]));
        };
        if row.receipt.delivery == Delivery::Withdrawn {
            return Ok((Some(Claim::Withdrawn), vec![]));
        }
        if row.receipt.delivery != Delivery::Pending {
            return Ok((Some(Claim::Delivered), vec![]));
        }
        if head(q).is_none_or(|head| head.message_id != r.message_id) || !may_start {
            return Ok((Some(Claim::Wait), vec![]));
        }
        row.receipt.delivery = Delivery::Turn { run_id: row.admission.run.run_id.clone() };
        q.started = Some(row.admission.clone());
        let mut writes = vec![put(id_key(&r.session_id, &r.message_id), &row, rev)?, put(queue_key(&r.session_id), &*q, q_rev)?];
        if chat_requests::lookup(&state, &r.session_id, &r.message_id, &row.admission.content_digest)?.is_none()
        {
            writes.extend(chat_requests::receipt_mutations(&state, &row.admission)?);
        }
        Ok((Some(Claim::Start(chat_requests::admitted(state.clone(), row.admission))), writes))
    })
}

pub(crate) struct StepBatch {
    queue_key: String,
    queue: SessionQueue,
    queue_rev: u64,
    records: Vec<(InputEnvelope, u64)>,
    pub step: u64,
}

impl StepBatch {
    pub fn select(
        state: &StateStore,
        session: &str,
        active_topic: Option<miumiu_core::TopicId>,
        step: u64,
    ) -> Result<Self> {
        let mut demoted_any = false;
        let (initial_queue, _) = read_queue(state, session)?;
        for p in initial_queue.queue.iter().filter(|p| p.kind == InputKind::Steer) {
            let Some((row, _)) = read(state, session, &p.message_id)? else {
                continue;
            };
            if row.receipt.delivery != Delivery::Pending {
                continue;
            }
            let target_topic = row.topic_id.or(row.admission.run.topic_id);
            if active_topic.is_some() && target_topic != active_topic {
                demote_steer_to_followup(state, session, &p.message_id)?;
                demoted_any = true;
            }
        }
        let (queue, queue_rev) = if demoted_any {
            read_queue(state, session)?
        } else {
            read_queue(state, session)?
        };
        let mut records = Vec::new();
        let mut bytes = 0;
        for p in queue.queue.iter().filter(|p| p.kind != InputKind::Followup).take(8) {
            let (row, rev) = read(state, session, &p.message_id)?.context("queued step input missing")?;
            if row.receipt.delivery != Delivery::Pending {
                continue;
            }
            if row.receipt.kind == InputKind::Steer {
                let target_topic = row.topic_id.or(row.admission.run.topic_id);
                if active_topic.is_some() && target_topic != active_topic {
                    continue;
                }
            }
            bytes += content_parts_text(&row.model).len();
            if bytes > STEP_INPUT_BYTES {
                break;
            }
            records.push((row, rev));
        }
        Ok(Self { queue_key: queue_key(session), queue, queue_rev, records, step })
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
            item.receipt.delivery = Delivery::Step { run_id: run.run_id.clone(), step: self.step };
            let r = &item.receipt;
            ensure!(r.session_id == run.session_id, "step crosses session");
            claimed.insert(r.sequence);
            writes.push(put(id_key(&r.session_id, &r.message_id), &item, *rev)?);
            writes.push(put(projection_key(r), Projection::new(run, r, &item.canonical), 0)?);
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
        Self { run: run.clone(), input: input.clone(), text: content_parts_text(parts) }
    }
    pub(crate) fn event_id(&self) -> String {
        format!("{}:input:{}", self.run.run_id, self.input.sequence)
    }
}

pub(crate) fn demote_steer_to_followup(
    state: &StateStore,
    session: &str,
    message_id: &str,
) -> Result<bool> {
    cas_session(state, session, "steer demotion changed repeatedly", |q, q_rev| {
        let Some(slot) = q.queue.iter_mut().find(|p| p.message_id == message_id) else {
            return Ok((Some(false), vec![]));
        };
        if slot.kind != InputKind::Steer {
            return Ok((Some(false), vec![]));
        }
        let Some((mut row, rev)) = read(state, session, message_id)? else {
            return Ok((Some(false), vec![]));
        };
        if row.receipt.delivery != Delivery::Pending || row.receipt.kind != InputKind::Steer {
            return Ok((Some(false), vec![]));
        }
        slot.kind = InputKind::Followup;
        row.receipt.kind = InputKind::Followup;
        let mut writes = vec![
            put(id_key(session, message_id), &row, rev)?,
            put(queue_key(session), &*q, q_rev)?,
        ];
        if chat_requests::lookup(state, session, message_id, &row.admission.content_digest)?
            .is_none()
        {
            writes.extend(chat_requests::receipt_mutations(state, &row.admission)?);
        }
        Ok((Some(true), writes))
    })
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
            StateMutation::Delete { key: key.into_bytes(), expected_revision: Some(entry.revision) },
        )])?;
    }
    Ok(())
}

pub(crate) fn pending_page(state: &StateStore, after: Option<&[u8]>) -> Result<(Vec<InputEnvelope>, Option<Vec<u8>>)> {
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
    cas_session(state, session, "input withdrawal changed repeatedly", |q, q_rev| {
        let Some(pos) = q.queue.iter().position(|r| r.request_id == request) else {
            return Ok((Some(false), vec![]));
        };
        let msg_id = q.queue[pos].message_id.clone();
        let (mut row, rev) = read(state, session, &msg_id)?.context("missing pending input")?;
        if row.receipt.delivery != Delivery::Pending {
            return Ok((Some(false), vec![]));
        }
        row.receipt.delivery = Delivery::Withdrawn;
        row.model.clear();
        row.canonical.clear();
        q.queue.remove(pos);
        Ok((Some(true), vec![put(id_key(session, &msg_id), &row, rev)?, put(queue_key(session), &*q, q_rev)?]))
    })
}

/// Drops everything queued for a purged session: inputs (they hold the
/// owner's text), its queue and its step projections, so nothing replays
/// into it after a restart.
pub(crate) fn forget_session(state: &StateStore, session: &str) -> Result<()> {
    let session = hash(session);
    for prefix in [format!("input/{session}/"), format!("project/{session}/")] {
        state.replace_prefix(NS, prefix, Vec::new())?;
    }
    if state.get(NS, format!("queue/{session}"))?.is_some() {
        state.apply(NS, vec![StateMutation::Delete { key: format!("queue/{session}").into_bytes(), expected_revision: None }])?;
    }
    Ok(())
}

/// The sessions with inputs still queued or projections still to replay.
pub(crate) fn sessions_with_inputs(state: &StateStore) -> Result<BTreeSet<String>> {
    let mut sessions = BTreeSet::new();
    let mut after = None;
    loop {
        let (rows, next) = pending_page(state, after.as_deref())?;
        sessions.extend(rows.into_iter().map(|row| row.receipt.session_id));
        let Some(next) = next else { break };
        after = Some(next);
    }
    let mut after = None;
    loop {
        let (rows, next) = projection_page(state, after.as_deref())?;
        sessions.extend(rows.into_iter().map(|row| row.input.session_id));
        let Some(next) = next else { break };
        after = Some(next);
    }
    Ok(sessions)
}

pub(crate) fn projection_page(state: &StateStore, after: Option<&[u8]>) -> Result<(Vec<Projection>, Option<Vec<u8>>)> {
    let page = state.scan_page_after(NS, "project/", after, 32, 128)?;
    Ok((page.entries.into_iter().map(|e| serde_json::from_value(e.value)).collect::<Result<_, _>>()?, page.next_after))
}

pub(crate) fn entered_run(state: &StateStore, session: &str, message_id: &str) -> Result<()> {
    cas_session(state, session, "input run entry changed repeatedly", |q, q_rev| {
        let Some(r) = receipt(state, session, message_id)? else {
            return Ok((Some(()), vec![]));
        };
        if let Some(pos) = q.queue.iter().position(|p| p.message_id == message_id) {
            ensure!(matches!(r.delivery, Delivery::Turn { .. }), "unclaimed turn start");
            q.queue.remove(pos);
            return Ok((Some(()), vec![put(queue_key(session), &*q, q_rev)?]));
        }
        Ok((Some(()), vec![]))
    })
}

/// Releases a claimed input whose run never started, so the inputs behind it can start.
/// It reads as withdrawn and will not run; an input that entered its run is left alone.
pub(crate) fn abandon_start(state: &StateStore, session: &str, message_id: &str) -> Result<()> {
    cas_session(state, session, "input start release changed repeatedly", |q, q_rev| {
        let Some(pos) = q.queue.iter().position(|p| p.message_id == message_id) else {
            return Ok((Some(()), vec![]));
        };
        let (mut row, rev) = read(state, session, message_id)?.context("missing claimed input")?;
        if !matches!(row.receipt.delivery, Delivery::Turn { .. }) {
            return Ok((Some(()), vec![]));
        }
        row.receipt.delivery = Delivery::Withdrawn;
        row.model.clear();
        row.canonical.clear();
        q.queue.remove(pos);
        Ok((Some(()), vec![put(id_key(session, message_id), &row, rev)?, put(queue_key(session), &*q, q_rev)?]))
    })
}

/// Called before opening daemon ingress; only claims without a created Run return to pending.
pub(crate) fn recover_claim(state: &StateStore, row: &InputEnvelope, run_exists: bool) -> Result<()> {
    let r = &row.receipt;
    if !matches!(r.delivery, Delivery::Turn { .. }) {
        return Ok(());
    }
    if run_exists {
        return entered_run(state, &r.session_id, &r.message_id);
    }
    cas_session(state, &r.session_id, "input recovery changed repeatedly", |q, q_rev| {
        ensure!(q.queue.iter().any(|p| p.sequence == r.sequence), "claim lacks its admission slot");
        let (mut current, rev) = read(state, &r.session_id, &r.message_id)?.context("claim lacks its input")?;
        ensure!(current.receipt.delivery == r.delivery, "claim changed during recovery");
        current.receipt.delivery = Delivery::Pending;
        Ok((Some(()), vec![put(queue_key(&r.session_id), &*q, q_rev)?, put(id_key(&r.session_id, &r.message_id), &current, rev)?]))
    })
}
