use super::model::*;
#[cfg(feature = "feature-work")]
use miumiu_core::WorkId;
#[cfg(feature = "feature-work")]
use mmdb::native_memory::OperationId;
#[cfg(feature = "feature-work")]
use mmdb::{StateMutation, StatePage};
use mmdb::StateStore;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
#[cfg(feature = "feature-work")]
use std::sync::Arc;

pub(crate) const NAMESPACE: &str = "runtime.work_v1";
const SCHEMA_KEY: &str = "meta/schema";
#[cfg(feature = "feature-work")]
const CURSOR_KEY: &str = "meta/change_cursor";

#[derive(Serialize, Deserialize)]
struct StoreHeader {
    version: u64,
    owner: String,
}

/// Check existing work data before any application recovery or maintenance.
/// This must also run when the selected profile or binary disables execution.
/// It never creates headers, repairs indices, or initializes notifications.
pub(crate) fn validate_existing_storage(state: &StateStore) -> WorkResult<()> {
    if let Some(entry) = state.get(NAMESPACE, SCHEMA_KEY).map_err(WorkError::Storage)? {
        let version = entry
            .value
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| WorkError::Corrupt("invalid work header version".into()))?;
        if version != SCHEMA_VERSION {
            return Err(WorkError::UnsupportedSchema(version));
        }
        let stored: StoreHeader = decode(entry.value)?;
        if stored.owner.is_empty() {
            return Err(WorkError::Corrupt("empty work owner".into()));
        }
    } else if state
        .scan_page_after(NAMESPACE, "", None, 1, 1)
        .map_err(WorkError::Storage)?
        .examined
        != 0
    {
        return Err(WorkError::Corrupt("missing work schema header".into()));
    }
    Ok(())
}

#[cfg(feature = "feature-work")]
#[derive(Serialize, Deserialize)]
struct OperationRecord {
    digest: String,
    receipt: WorkReceipt,
}

#[cfg(feature = "feature-work")]
pub(crate) enum CommitResult {
    Committed(WorkReceipt),
    CursorConflict,
    OperationConflict,
}

#[cfg(feature = "feature-work")]
#[derive(Clone)]
pub(crate) struct WorkStore {
    pub(super) state: Arc<StateStore>,
    #[cfg(test)]
    pub fail_commit_ack: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(feature = "feature-work")]
impl WorkStore {
    pub fn open(state: Arc<StateStore>, owner: &str) -> WorkResult<Self> {
        validate_existing_storage(&state)?;
        let header = StoreHeader {
            version: SCHEMA_VERSION,
            owner: owner.into(),
        };
        if state
            .get(NAMESPACE, SCHEMA_KEY)
            .map_err(WorkError::Storage)?
            .is_none()
        {
            let result = state.apply(NAMESPACE, vec![put(SCHEMA_KEY.into(), &header, 0)?]);
            if let Err(error) = result {
                if !matches!(error, mmdb::core::Error::StateRevisionConflict { .. }) {
                    return Err(WorkError::Storage(error));
                }
            }
        }
        let stored: StoreHeader = decode(
            state
                .get(NAMESPACE, SCHEMA_KEY)
                .map_err(WorkError::Storage)?
                .ok_or_else(|| WorkError::Corrupt("missing schema header".into()))?
                .value,
        )?;
        if stored.version != SCHEMA_VERSION {
            return Err(WorkError::UnsupportedSchema(stored.version));
        }
        if stored.owner != owner {
            return Err(WorkError::Unauthorized);
        }
        Ok(Self {
            state,
            #[cfg(test)]
            fail_commit_ack: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    pub(super) fn persist_intent(&self, ns: &str, writes: Vec<StateMutation>) -> WorkResult<()> {
        let writes: Vec<_> = writes
            .into_iter()
            .map(|m| mmdb::NamespacedStateMutation::new(ns, m))
            .collect();
        self.state
            .apply_namespaced(writes)
            .map_err(WorkError::Storage)
    }

    pub fn get_rev<T: DeserializeOwned>(&self, key: &str) -> WorkResult<Option<(T, u64)>> {
        self.state
            .get(NAMESPACE, key)
            .map_err(WorkError::Storage)?
            .map(|entry| Ok((decode(entry.value)?, entry.revision)))
            .transpose()
    }

    pub fn get<T: DeserializeOwned>(&self, key: &str) -> WorkResult<Option<T>> {
        Ok(self.get_rev(key)?.map(|(v, _)| v))
    }

    pub fn require<T: DeserializeOwned>(&self, key: &str) -> WorkResult<T> {
        self.get(key)?.ok_or(WorkError::NotFound)
    }

    pub fn work(&self, id: WorkId) -> WorkResult<WorkState> {
        let (work, revision): (WorkState, u64) =
            self.get_rev(&work_key(id))?.ok_or(WorkError::NotFound)?;
        if work.schema_version != SCHEMA_VERSION {
            return Err(WorkError::UnsupportedSchema(work.schema_version));
        }
        if work.work_id != id || work.revision != revision {
            return Err(WorkError::Corrupt(
                "work identity or revision mismatch".into(),
            ));
        }
        Ok(work)
    }

    pub fn spec(&self, id: WorkId, revision: u64) -> WorkResult<WorkSpec> {
        let spec: WorkSpec = self.require(&numbered(id, "spec", revision))?;
        if spec.revision != revision {
            return Err(WorkError::Corrupt("spec revision mismatch".into()));
        }
        Ok(spec)
    }

    pub fn replay(&self, operation: OperationId, digest: &str) -> WorkResult<Option<WorkReceipt>> {
        let Some(stored) = self.get::<OperationRecord>(&operation_key(operation))? else {
            return Ok(None);
        };
        if stored.digest != digest {
            return Err(WorkError::IdempotencyConflict);
        }
        // A prior commit may have made the receipt visible but failed its
        // durability acknowledgement. Do not turn that read into success.
        self.state
            .confirm_durable()
            .map_err(|_| WorkError::CommitUnknown { operation })?;
        Ok(Some(stored.receipt))
    }

    pub(super) fn mark_external_write(&self, id: WorkId, cycle_no: u64) -> WorkResult<()> {
        self.state
            .apply(
                NAMESPACE,
                vec![StateMutation::Put {
                    key: format!("work/{id}/external_write/{cycle_no:020}").into_bytes(),
                    value: serde_json::Value::Bool(true),
                    expected_revision: None,
                }],
            )
            .map_err(WorkError::Storage)
    }

    pub(super) fn has_external_write(&self, id: WorkId, cycle_no: u64) -> WorkResult<bool> {
        Ok(self
            .state
            .get(NAMESPACE, format!("work/{id}/external_write/{cycle_no:020}"))
            .map_err(WorkError::Storage)?
            .is_some())
    }

    pub(super) fn receipt(&self, operation: OperationId) -> WorkResult<Option<WorkReceipt>> {
        let Some(stored) = self.get::<OperationRecord>(&operation_key(operation))? else {
            return Ok(None);
        };
        self.state
            .confirm_durable()
            .map_err(|_| WorkError::CommitUnknown { operation })?;
        Ok(Some(stored.receipt))
    }

    pub fn commit(
        &self,
        previous: Option<&WorkState>,
        change: &Change,
        operation: OperationId,
        digest: &str,
        reservation: Option<&crate::runtime::run::ReservedRunCommit>,
    ) -> WorkResult<CommitResult> {
        let cursor: Option<(u64, u64)> = self.get_rev(CURSOR_KEY)?;
        let next_cursor = cursor
            .as_ref()
            .map_or(0, |(c, _)| *c)
            .checked_add(1)
            .ok_or(WorkError::LimitExceeded)?;
        let mut indexed = change.state.clone();
        if indexed.can_run()
            && previous.is_none_or(|p| !p.can_run() || p.answer_priority != indexed.answer_priority)
        {
            indexed.queue_cursor = next_cursor;
        }
        let work = &indexed;
        let receipt = WorkReceipt {
            operation_id: operation,
            work_id: work.work_id,
            revision: work.revision,
            event_sequence: work.revision,
            change_cursor: next_cursor,
            input_sequence: change.input_sequence,
            delivery_version: change.delivery_version,
            attention: change.attention,
        };
        let event = WorkEvent {
            operation_id: operation,
            work_id: work.work_id,
            sequence: work.revision,
            revision: work.revision,
            change_cursor: next_cursor,
            cycle_no: work.cycle_no,
            spec_revision: work.spec_revision,
            control_revision: work.control_revision,
            assignment: change.execution_binding.or_else(|| work.binding()),
            run_id: change.run_id.clone(),
            input_sequence: change.input_sequence,
            delivery_version: change.delivery_version,
            attention: change.attention,
            kind: change.event.clone(),
            source: change.source.clone(),
            at_ms: work.updated_at_ms,
        };
        // Check operation and work before the shared cursor. A cursor retry
        // must never hide a user-visible work conflict or duplicate command.
        let mut mutations = vec![
            put(
                operation_key(operation),
                &OperationRecord {
                    digest: digest.into(),
                    receipt: receipt.clone(),
                },
                0,
            )?,
            put(
                work_key(work.work_id),
                work,
                previous.map_or(0, |w| w.revision),
            )?,
            put(
                CURSOR_KEY.into(),
                &next_cursor,
                cursor.map_or(0, |(_, rev)| rev),
            )?,
            // A harness dispatch fences this marker in the same batch as its
            // intent. Work revisions are domain revisions; an unchanged CAS
            // on the work record itself would incorrectly increment them.
            StateMutation::Put {
                key: harness_guard_key(work.work_id).into_bytes(),
                value: serde_json::Value::Null,
                expected_revision: None,
            },
            put(numbered(work.work_id, "event", work.revision), &event, 0)?,
            put(format!("change/{next_cursor:020}"), &event, 0)?,
        ];
        for record in &change.records {
            mutations.push(record_mutation(work.work_id, record)?);
        }
        let mut mutations: Vec<_> = mutations
            .into_iter()
            .map(|m| mmdb::NamespacedStateMutation::new(NAMESPACE, m))
            .collect();
        mutations.extend(change.child_checkpoint.iter().cloned());
        let result = match reservation {
            Some(reservation) => reservation.apply_with(&self.state, mutations),
            None => self.state.apply_namespaced(mutations),
        };
        match result {
            Ok(()) => {
                #[cfg(test)]
                if self
                    .fail_commit_ack
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(WorkError::CommitUnknown { operation });
                }
                Ok(CommitResult::Committed(receipt))
            }
            Err(mmdb::core::Error::StateRevisionConflict {
                key,
                expected,
                actual,
                namespace,
            }) => {
                if namespace != NAMESPACE {
                    Err(WorkError::Invalid("run or session reservation conflict"))
                } else if key == operation_key(operation).as_bytes() {
                    Ok(CommitResult::OperationConflict)
                } else if key == work_key(work.work_id).as_bytes() {
                    Err(WorkError::RevisionConflict { expected, actual })
                } else if key == CURSOR_KEY.as_bytes() {
                    Ok(CommitResult::CursorConflict)
                } else {
                    Err(WorkError::Corrupt(
                        "a child record changed outside its work transaction".into(),
                    ))
                }
            }
            Err(_) => Err(WorkError::CommitUnknown { operation }),
        }
    }

    pub fn page<T: DeserializeOwned>(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<T>> {
        let limit = page_size(limit)?;
        let scanned = self.scan(prefix, after, limit + 1)?;
        let mut entries = scanned.entries;
        let more = entries.len() > limit;
        entries.truncate(limit);
        let next = if more {
            entries
                .last()
                .map(|entry| {
                    String::from_utf8(entry.key.clone())
                        .map_err(|_| WorkError::Corrupt("non-text work key".into()))
                })
                .transpose()?
        } else {
            cursor_text(scanned.next_after)?
        };
        let items = entries
            .into_iter()
            .map(|entry| decode(entry.value))
            .collect::<WorkResult<_>>()?;
        Ok(Page { items, next })
    }

    fn all_works(&self) -> WorkResult<Vec<WorkState>> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let scanned = self.scan("works/", after.as_deref(), 256)?;
            let next_after = cursor_text(scanned.next_after)?;
            for entry in scanned.entries {
                out.push(decode::<WorkState>(entry.value)?);
            }
            if next_after.is_none() {
                return Ok(out);
            }
            after = next_after;
        }
    }

    pub fn list(&self, after: Option<&str>, limit: usize) -> WorkResult<Page<WorkState>> {
        self.sorted_work_page("list/all/", after, limit, |w| {
            Some(format!(
                "list/all/{:020}/{:020}/{}",
                u64::MAX - w.updated_at_ms,
                w.revision,
                w.work_id
            ))
        })
    }

    pub fn ready(&self, after: Option<&str>, limit: usize) -> WorkResult<Page<WorkState>> {
        self.sorted_work_page("ready/", after, limit, |w| {
            w.can_run()
                .then(|| format!("ready/{:020}/{:020}/{}", w.queue_cursor, w.revision, w.work_id))
        })
    }

    pub(super) fn unfinished(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<WorkState>> {
        let mut page = self.list(after, limit)?;
        page.items.retain(|w| w.active_run.is_some());
        Ok(page)
    }

    fn sorted_work_page(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
        key_of: impl Fn(&WorkState) -> Option<String>,
    ) -> WorkResult<Page<WorkState>> {
        if after.is_some_and(|a| !a.starts_with(prefix) || a.len() > 512) {
            return Err(WorkError::Invalid("cursor belongs to another query"));
        }
        let limit = page_size(limit)?;
        let mut rows = self
            .all_works()?
            .into_iter()
            .filter_map(|w| {
                let key = key_of(&w)?;
                after.is_none_or(|a| key.as_str() > a).then_some((key, w))
            })
            .collect::<Vec<_>>();
        rows.sort_by(|(a, _), (b, _)| a.cmp(b));
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = more
            .then(|| rows.last().map(|(k, _)| k.clone()))
            .flatten();
        Ok(Page {
            items: rows.into_iter().map(|(_, w)| w).collect(),
            next,
        })
    }

    fn scan(&self, prefix: &str, after: Option<&str>, limit: usize) -> WorkResult<StatePage> {
        if after.is_some_and(|a| !a.starts_with(prefix) || a.len() > 512) {
            return Err(WorkError::Invalid("cursor belongs to another query"));
        }
        self.state
            .scan_page_after(
                NAMESPACE,
                prefix,
                after.map(str::as_bytes),
                limit,
                (limit * 4).min(512),
            )
            .map_err(WorkError::Storage)
    }
}

#[cfg(feature = "feature-work")]
fn cursor_text(cursor: Option<Vec<u8>>) -> WorkResult<Option<String>> {
    cursor
        .map(|bytes| {
            String::from_utf8(bytes).map_err(|_| WorkError::Corrupt("non-text work cursor".into()))
        })
        .transpose()
}

#[cfg(feature = "feature-work")]
fn record_mutation(id: WorkId, record: &RecordChange) -> WorkResult<StateMutation> {
    let put_child = |key: String, value: &serde_json::Value| -> WorkResult<StateMutation> {
        if serde_json::to_vec(value)?.len() > MAX_COMMAND_BYTES {
            return Err(WorkError::LimitExceeded);
        }
        Ok(StateMutation::Put {
            key: key.into_bytes(),
            value: value.clone(),
            expected_revision: None,
        })
    };
    match record {
        RecordChange::Spec(v) => put_child(numbered(id, "spec", v.revision), &serde_json::to_value(v)?),
        RecordChange::Cycle(v) => put_child(numbered(id, "cycle", v.number), &serde_json::to_value(v)?),
        RecordChange::Input(v) => put_child(numbered(id, "input", v.sequence), &serde_json::to_value(v)?),
        RecordChange::Attention(v) => put_child(numbered(id, "attention", v.id), &serde_json::to_value(v)?),
        RecordChange::Assignment(v) => put_child(
            format!("work/{id}/assignment/{}", v.binding.assignment_id),
            &serde_json::to_value(v)?,
        ),
        RecordChange::Round(v) => put_child(round_key(id, &v.run_id), &serde_json::to_value(v)?),
        RecordChange::Report(v) => put_child(report_key(id, &v.run_id), &serde_json::to_value(v)?),
        RecordChange::Delivery(v) => put_child(numbered(id, "delivery", v.version), &serde_json::to_value(v)?),
        RecordChange::ProgressEvidence(v) => put_child(
            evidence_key(id, v.cycle_no, &v.source)?,
            &serde_json::to_value(v)?,
        ),
    }
}

#[cfg(feature = "feature-work")]
pub(crate) fn work_key(id: WorkId) -> String {
    format!("works/{id}")
}
#[cfg(feature = "feature-work")]
pub(crate) fn numbered(id: WorkId, kind: &str, number: u64) -> String {
    format!("work/{id}/{kind}/{number:020}")
}
#[cfg(feature = "feature-work")]
pub(crate) fn round_key(id: WorkId, run: &str) -> String {
    format!("work/{id}/round/{run}")
}
#[cfg(feature = "feature-work")]
pub(crate) fn report_key(id: WorkId, run: &str) -> String {
    format!("work/{id}/report/{run}")
}
#[cfg(feature = "feature-work")]
pub(crate) fn evidence_key(
    id: WorkId,
    cycle: u64,
    pin: &mmdb::context::RecordPin,
) -> WorkResult<String> {
    let digest = blake3::hash(&serde_json::to_vec(pin)?).to_hex();
    Ok(format!("work/{id}/evidence/{cycle:020}/{digest}"))
}
#[cfg(feature = "feature-work")]
fn operation_key(id: OperationId) -> String {
    format!("operation/{id}")
}

#[cfg(feature = "feature-work")]
fn put<T: Serialize>(key: String, value: &T, expected_revision: u64) -> WorkResult<StateMutation> {
    let value = serde_json::to_value(value)?;
    if serde_json::to_vec(&value)?.len() > MAX_COMMAND_BYTES {
        return Err(WorkError::LimitExceeded);
    }
    Ok(StateMutation::Put {
        key: key.into_bytes(),
        value,
        expected_revision: Some(expected_revision),
    })
}

fn decode<T: DeserializeOwned>(value: serde_json::Value) -> WorkResult<T> {
    serde_json::from_value(value).map_err(|e| WorkError::Corrupt(e.to_string()))
}

#[cfg(feature = "feature-work")]
fn page_size(limit: usize) -> WorkResult<usize> {
    match limit {
        0 => Ok(DEFAULT_PAGE_SIZE),
        1..=MAX_PAGE_SIZE => Ok(limit),
        _ => Err(WorkError::LimitExceeded),
    }
}

#[cfg(feature = "feature-work")]
pub(super) fn harness_guard_key(id: WorkId) -> String {
    format!("dispatch_guard/{id}")
}

#[cfg(feature = "feature-work")]
fn harness_guard(
    state: &StateStore,
    binding: miumiu_core::WorkBinding,
    run_id: &str,
    active_only: bool,
) -> anyhow::Result<(mmdb::NamespacedStateMutation, bool)> {
    let id = binding.work_id;
    let key = harness_guard_key(id);
    let revision = state.get(NAMESPACE, &key)?.map_or(0, |row| row.revision);
    let work: WorkState = serde_json::from_value(
        state
            .get(NAMESPACE, work_key(id))?
            .ok_or(WorkError::NotFound)?
            .value,
    )?;
    let round: ExecutionRound = serde_json::from_value(
        state
            .get(NAMESPACE, round_key(id, run_id))?
            .ok_or(WorkError::NotFound)?
            .value,
    )?;
    let base_ok = round.binding == binding
        && round.run_id == run_id
        && work.is_round_current(binding, run_id, round.spec_revision, round.control_revision);
    let ok = if active_only {
        let usage = state
            .get(NAMESPACE, super::usage::usage_key(id))?
            .and_then(|row| serde_json::from_value::<super::usage::WorkUsage>(row.value).ok());
        base_ok
            && !work.execution_sealed
            && usage.is_some_and(|u| u.active_run.as_deref() == Some(run_id))
            && matches!(round.status, RoundStatus::Reserved | RoundStatus::Delivered)
    } else {
        base_ok && matches!(round.status, RoundStatus::Delivered)
    };
    Ok((
        mmdb::NamespacedStateMutation::new(
            NAMESPACE,
            StateMutation::Put {
                key: key.into_bytes(),
                value: serde_json::Value::Null,
                expected_revision: Some(revision),
            },
        ),
        ok,
    ))
}

/// Read the fence before examining authority. Any Work change between these
/// reads and the caller's commit invalidates its compare-and-swap.
#[cfg(feature = "feature-work")]
pub(crate) fn harness_dispatch_guard(
    state: &StateStore,
    binding: miumiu_core::WorkBinding,
    run_id: &str,
) -> anyhow::Result<mmdb::NamespacedStateMutation> {
    let (mutation, ok) = harness_guard(state, binding, run_id, true)?;
    anyhow::ensure!(ok, WorkError::StaleExecution);
    Ok(mutation)
}

#[cfg(feature = "feature-work")]
pub(crate) fn harness_result_guard(
    state: &StateStore,
    binding: miumiu_core::WorkBinding,
    run_id: &str,
) -> anyhow::Result<(mmdb::NamespacedStateMutation, bool)> {
    harness_guard(state, binding, run_id, false)
}
