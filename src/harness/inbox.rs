//! Durable per-session admission. A queue position belongs to exactly one
//! turn or native model request. A pending inject never creates a turn.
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
use std::sync::Arc;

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

#[derive(Serialize, Deserialize)]
struct Head {
    session: String,
    last: u64,
    positions: Vec<u64>,
}

fn hash(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex().to_string()
}
fn id_key(s: &str, id: &str) -> String {
    format!("input/{}/{}", hash(s), hash(id))
}
fn prefix(s: &str) -> String {
    format!("pending/{}/", hash(s))
}
fn position_key(s: &str, n: u64) -> String {
    format!("{}{n:020}", prefix(s))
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
fn remove(key: String, rev: u64) -> NamespacedStateMutation {
    NamespacedStateMutation::new(
        NS,
        StateMutation::Delete {
            key: key.into_bytes(),
            expected_revision: Some(rev),
        },
    )
}

fn read(state: &StateStore, session: &str, id: &str) -> Result<Option<(InputEnvelope, u64)>> {
    state
        .get(NS, id_key(session, id))?
        .map(|e| Ok((serde_json::from_value(e.value)?, e.revision)))
        .transpose()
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
    let head_key = format!("head/{}", hash(session));
    for _ in 0..32 {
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
        let head = state.get(NS, &head_key)?;
        let rev = head.as_ref().map_or(0, |h| h.revision);
        let mut head = head
            .map(|h| serde_json::from_value::<Head>(h.value))
            .transpose()?
            .unwrap_or_else(|| Head {
                session: session.clone(),
                last: 0,
                positions: Vec::new(),
            });
        let mut positions = Vec::new();
        for position in head.positions {
            if state.get(NS, position_key(session, position))?.is_some() {
                positions.push(position);
            }
        }
        let sequence = head
            .last
            .checked_add(1)
            .context("input sequence exhausted")?;
        ensure!(positions.len() < CAPACITY, "session input queue full");
        positions.push(sequence);
        head.positions = positions;
        head.last = sequence;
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
        let mut writes = vec![
            put(head_key.clone(), head, rev)?,
            put(id_key(session, &admission.message_id), &record, 0)?,
            put(position_key(session, sequence), &record.receipt, 0)?,
        ];
        if kind == InputKind::Followup {
            writes.extend(chat_requests::receipt_mutations(state, &admission)?);
        }
        match state.apply_namespaced(writes) {
            Ok(()) => {
                return Ok(Admission {
                    record,
                    fresh: true,
                })
            }
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("input queue changed repeatedly")
}

fn pending(state: &StateStore, session: &str) -> Result<Vec<(InputReceipt, u64)>> {
    let Some(entry) = state.get(NS, format!("head/{}", hash(session)))? else {
        return Ok(vec![]);
    };
    let head: Head = serde_json::from_value(entry.value)?;
    ensure!(
        head.session == session && head.positions.len() <= CAPACITY,
        "invalid queue head"
    );
    let mut result = Vec::new();
    for n in head.positions {
        if let Some(p) = state.get(NS, position_key(session, n))? {
            result.push((serde_json::from_value(p.value)?, p.revision));
        }
    }
    Ok(result)
}

pub(crate) fn latest_started(
    state: &StateStore,
    session: &str,
) -> Result<Option<ChatRequestReceipt>> {
    state
        .get(NS, format!("started/{}", hash(session)))?
        .map(|e| Ok(serde_json::from_value(e.value)?))
        .transpose()
}

pub(crate) enum Claim {
    Wait,
    Delivered,
    Withdrawn,
    Start(HumanInputReceipt),
}

/// The caller holds the session execution lock. Distinct waiting drivers can
/// wake in any order; only the oldest wake-capable input may claim a turn.
pub(crate) fn claim_turn(state: Arc<StateStore>, input: &InputEnvelope) -> Result<Claim> {
    for _ in 0..32 {
        match try_claim_turn(state.clone(), input) {
            Err(e)
                if matches!(
                    e.downcast_ref::<mmdb::core::Error>(),
                    Some(mmdb::core::Error::StateRevisionConflict { .. })
                ) =>
            {
                continue
            }
            value => return value,
        }
    }
    anyhow::bail!("input turn claim changed repeatedly")
}
fn try_claim_turn(state: Arc<StateStore>, input: &InputEnvelope) -> Result<Claim> {
    let r = &input.receipt;
    let (mut row, rev) = read(&state, &r.session_id, &r.message_id)?.context("input lost")?;
    if row.receipt.delivery == Delivery::Withdrawn {
        return Ok(Claim::Withdrawn);
    }
    if row.receipt.delivery != Delivery::Pending {
        return Ok(Claim::Delivered);
    }
    let first = pending(&state, &r.session_id)?
        .into_iter()
        .find(|(p, _)| p.delivery == Delivery::Pending && p.kind != InputKind::Inject);
    let Some((first, pos_rev)) = first else {
        return Ok(Claim::Wait);
    };
    if first.message_id != r.message_id {
        return Ok(Claim::Wait);
    }
    row.receipt.delivery = Delivery::Turn {
        run_id: row.admission.run.run_id.clone(),
    };
    let mut writes = vec![
        put(id_key(&r.session_id, &r.message_id), &row, rev)?,
        put(
            position_key(&r.session_id, r.sequence),
            &row.receipt,
            pos_rev,
        )?,
    ];
    let started_key = format!("started/{}", hash(&r.session_id));
    let started_rev = state.get(NS, &started_key)?.map_or(0, |e| e.revision);
    writes.push(put(started_key, &row.admission, started_rev)?);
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
    Ok(Claim::Start(chat_requests::admitted(state, row.admission)))
}

pub(crate) struct StepBatch {
    records: Vec<(InputEnvelope, u64, u64)>,
    pub step: u64,
}
impl StepBatch {
    pub fn select(state: &StateStore, session: &str, step: u64) -> Result<Self> {
        let mut records = Vec::new();
        let mut bytes = 0;
        for (p, pos_rev) in pending(state, session)?
            .into_iter()
            .filter(|(p, _)| p.kind != InputKind::Followup && p.delivery == Delivery::Pending)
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
            records.push((row, rev, pos_rev));
        }
        Ok(Self { records, step })
    }
    pub fn rows(&self) -> impl Iterator<Item = &InputEnvelope> {
        self.records.iter().map(|(row, _, _)| row)
    }
    pub fn truncate(&mut self, len: usize) {
        self.records.truncate(len);
    }
    pub fn mutations(&self, run: &RunContext) -> Result<Vec<NamespacedStateMutation>> {
        let mut writes = vec![];
        for (item, rev, pos_rev) in &self.records {
            let mut item = item.clone();
            item.receipt.delivery = Delivery::Step {
                run_id: run.run_id.clone(),
                step: self.step,
            };
            let r = &item.receipt;
            ensure!(r.session_id == run.thread_id, "step crosses session");
            writes.push(put(id_key(&r.session_id, &r.message_id), &item, *rev)?);
            writes.push(remove(position_key(&r.session_id, r.sequence), *pos_rev));
            // A projection may have to finish after the daemon restarts.
            writes.push(put(
                projection_key(r),
                Projection::new(run, r, &item.canonical),
                0,
            )?);
        }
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
fn projection_key(r: &InputReceipt) -> String {
    format!("project/{}/{:020}", hash(&r.session_id), r.sequence)
}
pub(crate) fn clear_payload(state: &StateStore, r: &InputReceipt) -> Result<()> {
    if let Some((mut row, rev)) = read(state, &r.session_id, &r.message_id)? {
        if row.model.is_empty() && row.canonical.is_empty() {
            return Ok(());
        }
        row.model.clear();
        row.canonical.clear();
        state.apply_namespaced(vec![put(id_key(&r.session_id, &r.message_id), &row, rev)?])?;
    }
    Ok(())
}

pub(crate) fn projected(state: &StateStore, r: &InputReceipt) -> Result<()> {
    clear_payload(state, r)?;
    let key = projection_key(r);
    if let Some(entry) = state.get(NS, &key)? {
        state.apply_namespaced(vec![remove(key, entry.revision)])?;
    }
    Ok(())
}

pub(crate) fn pending_page(
    state: &StateStore,
    after: Option<&[u8]>,
) -> Result<(Vec<InputEnvelope>, Option<Vec<u8>>)> {
    let page = state.scan_page_after(NS, "pending/", after, 32, 128)?;
    let mut rows = Vec::new();
    for e in page.entries {
        let r: InputReceipt = serde_json::from_value(e.value)?;
        if r.kind != InputKind::Inject {
            if let Some((row, _)) = read(state, &r.session_id, &r.message_id)? {
                rows.push(row);
            }
        }
    }
    Ok((rows, page.next_after))
}

pub(crate) fn withdraw(state: &StateStore, session: &str, request: &str) -> Result<bool> {
    for (r, pos_rev) in pending(state, session)? {
        if r.request_id != request {
            continue;
        }
        let (mut row, rev) =
            read(state, session, &r.message_id)?.context("missing pending input")?;
        if row.receipt.delivery != Delivery::Pending {
            return Ok(false);
        }
        row.receipt.delivery = Delivery::Withdrawn;
        row.model.clear();
        row.canonical.clear();
        match state.apply_namespaced(vec![
            put(id_key(session, &r.message_id), &row, rev)?,
            remove(position_key(session, r.sequence), pos_rev),
        ]) {
            Ok(()) => return Ok(true),
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(false)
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
    let Some(r) = receipt(state, session, message_id)? else {
        return Ok(());
    };
    let key = position_key(session, r.sequence);
    if let Some(slot) = state.get(NS, &key)? {
        ensure!(
            matches!(r.delivery, Delivery::Turn { .. }),
            "unclaimed turn start"
        );
        state.apply_namespaced(vec![remove(key, slot.revision)])?;
    }
    Ok(())
}

/// Called before opening daemon ingress, after ordinary run recovery.
/// Only a claim whose Run was never created can be returned to the queue.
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
    let key = position_key(&r.session_id, r.sequence);
    let slot = state
        .get(NS, &key)?
        .context("claim lacks its admission slot")?;
    let (mut current, rev) =
        read(state, &r.session_id, &r.message_id)?.context("claim lacks its input")?;
    ensure!(
        current.receipt.delivery == r.delivery,
        "claim changed during recovery"
    );
    current.receipt.delivery = Delivery::Pending;
    state.apply_namespaced(vec![
        put(key, &current.receipt, slot.revision)?,
        put(id_key(&r.session_id, &r.message_id), &current, rev)?,
    ])?;
    Ok(())
}
