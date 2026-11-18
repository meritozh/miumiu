use super::{contracts::*, model::*};
use miumiu_core::WorkId;
use mmdb::native_memory::OperationId;
use mmdb::{StateMutation, StatePage, StateStore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::sync::Arc;

pub(crate) const NAMESPACE: &str = "runtime.work_v1";
const SCHEMA_KEY: &str = "meta/schema";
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
    let header = state
        .get(NAMESPACE, SCHEMA_KEY)
        .map_err(WorkError::Storage)?;
    if let Some(entry) = &header {
        check_work_header(&entry.value)?;
        let stored: StoreHeader = decode(entry.value.clone())?;
        if stored.owner.is_empty() {
            return Err(WorkError::Corrupt("empty work owner".into()));
        }
    } else {
        require_empty_namespace(state, NAMESPACE, "missing work schema header")?;
    }
    if super::inbox::WorkInbox::validate_existing(state)? && header.is_none() {
        return Err(WorkError::Corrupt(
            "inbox exists without work schema header".into(),
        ));
    }
    Ok(())
}

// WorkState rows keep their original schema. The header fences older writers
// before the first coding intake or environment record becomes visible.
const CODING_STORE_VERSION: u64 = 2;
const GRAPH_STORE_VERSION: u64 = 3;
const RESTART_STORE_VERSION: u64 = 4;
const PERSONAL_AGENT_STORE_VERSION: u64 = 5;

/// The graph creation batch owns this fence. A B1 daemon must fail startup
/// before either the recoverer or the work driver can interpret the child.
pub(crate) fn graph_format_fence(
    state: &StateStore,
) -> WorkResult<Option<mmdb::NamespacedStateMutation>> {
    let row = state
        .get(NAMESPACE, SCHEMA_KEY)
        .map_err(WorkError::Storage)?
        .ok_or_else(|| WorkError::Corrupt("missing work header".into()))?;
    check_work_header(&row.value)?;
    let mut header: StoreHeader = decode(row.value)?;
    if header.version >= GRAPH_STORE_VERSION {
        return Ok(None);
    }
    header.version = GRAPH_STORE_VERSION;
    Ok(Some(mmdb::NamespacedStateMutation::new(
        NAMESPACE,
        put(SCHEMA_KEY.into(), &header, row.revision)?,
    )))
}
fn check_work_header(value: &serde_json::Value) -> WorkResult<()> {
    match value.get("version").and_then(|v| v.as_u64()) {
        Some(
            SCHEMA_VERSION
            | CODING_STORE_VERSION
            | GRAPH_STORE_VERSION
            | RESTART_STORE_VERSION
            | PERSONAL_AGENT_STORE_VERSION,
        ) => Ok(()),
        _ => check_schema_version(value, SCHEMA_VERSION, "work header"),
    }
}

pub(super) fn check_schema_version(
    value: &serde_json::Value,
    expected: u64,
    kind: &str,
) -> WorkResult<()> {
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| WorkError::Corrupt(format!("invalid {kind} version")))?;
    if version != expected {
        return Err(WorkError::UnsupportedSchema(version));
    }
    Ok(())
}

pub(super) fn require_empty_namespace(
    state: &StateStore,
    namespace: &str,
    reason: &str,
) -> WorkResult<()> {
    let page = state
        .scan_page_after(namespace, "", None, 1, 1)
        .map_err(WorkError::Storage)?;
    // A tombstone is evidence of an existing namespace too. Do not recreate a
    // deleted header just because the first bounded page has no live rows.
    if page.examined != 0 {
        return Err(WorkError::Corrupt(reason.into()));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct OperationRecord {
    digest: String,
    receipt: WorkReceipt,
}

#[derive(Serialize, Deserialize)]
struct IndexEntry {
    work_id: WorkId,
    revision: u64,
}

pub(crate) enum CommitResult {
    Committed(WorkReceipt),
    CursorConflict,
    OperationConflict,
}

pub(crate) struct WorkStore {
    pub(super) state: Arc<StateStore>,
    pub(super) inbox: super::inbox::WorkInbox,
    #[cfg(test)]
    pub fail_commit_ack: std::sync::atomic::AtomicBool,
}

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
        if !matches!(
            stored.version,
            SCHEMA_VERSION
                | CODING_STORE_VERSION
                | GRAPH_STORE_VERSION
                | RESTART_STORE_VERSION
                | PERSONAL_AGENT_STORE_VERSION
        ) {
            return Err(WorkError::UnsupportedSchema(stored.version));
        }
        if stored.owner != owner {
            return Err(WorkError::Unauthorized);
        }
        let store = Self {
            inbox: super::inbox::WorkInbox::open(state.clone())?,
            state,
            #[cfg(test)]
            fail_commit_ack: std::sync::atomic::AtomicBool::new(false),
        };
        store.upgrade_dispatch_indices()?;
        store.inbox.initialize(&store)?;
        Ok(store)
    }

    pub(super) fn persist_intent(
        &self,
        ns: &str,
        writes: Vec<StateMutation>,
        coding: bool,
    ) -> WorkResult<()> {
        let mut writes: Vec<_> = writes
            .into_iter()
            .map(|m| mmdb::NamespacedStateMutation::new(ns, m))
            .collect();
        if coding {
            let header: Stored<StoreHeader> = self.require(SCHEMA_KEY)?;
            if header.value.version == SCHEMA_VERSION {
                let mut upgraded = header.value;
                upgraded.version = CODING_STORE_VERSION;
                writes.push(mmdb::NamespacedStateMutation::new(
                    NAMESPACE,
                    put(SCHEMA_KEY.into(), &upgraded, header.revision)?,
                ));
            }
        }
        self.state
            .apply_namespaced(writes)
            .map_err(WorkError::Storage)
    }

    pub(super) fn change_cursor(&self) -> WorkResult<u64> {
        Ok(self.get::<u64>(CURSOR_KEY)?.map_or(0, |v| v.value))
    }

    pub(super) fn operation_receipt(
        &self,
        operation: OperationId,
    ) -> WorkResult<Option<WorkReceipt>> {
        let receipt = self.get::<OperationRecord>(&operation_key(operation))?;
        self.state
            .confirm_durable()
            .map_err(|_| WorkError::CommitUnknown { operation })?;
        Ok(receipt.map(|r| r.value.receipt))
    }

    fn upgrade_dispatch_indices(&self) -> WorkResult<()> {
        if self
            .state
            .get(NAMESPACE, "meta/dispatch_indices_v2")
            .map_err(WorkError::Storage)?
            .is_some()
        {
            return Ok(());
        }
        let mut after = None;
        loop {
            let page = self
                .state
                .scan_page_after(NAMESPACE, "work/", after.as_deref(), 50, 200)
                .map_err(WorkError::Storage)?;
            let mut mutations = Vec::new();
            for entry in page.entries {
                let key = String::from_utf8(entry.key)
                    .map_err(|_| WorkError::Corrupt("invalid work key".into()))?;
                if key.ends_with("/current") {
                    let work: WorkState = decode(entry.value)?;
                    for key in index_keys(&work)
                        .into_iter()
                        .filter(|k| k.starts_with("active/") || k.starts_with("priority/"))
                    {
                        let value = serde_json::to_value(IndexEntry {
                            work_id: work.work_id,
                            revision: work.revision,
                        })?;
                        if let Some(existing) = self
                            .state
                            .get(NAMESPACE, &key)
                            .map_err(WorkError::Storage)?
                        {
                            if existing.value != value || existing.revision != 1 {
                                return Err(WorkError::Corrupt(
                                    "dispatch index changed during migration".into(),
                                ));
                            }
                        } else {
                            mutations.push(StateMutation::Put {
                                key: key.into_bytes(),
                                value,
                                expected_revision: Some(0),
                            });
                        }
                    }
                } else if key.contains("/input/") {
                    let input: WorkInput = decode(entry.value)?;
                    if input.status == InputStatus::Pending {
                        let work_id = key
                            .split('/')
                            .nth(1)
                            .ok_or_else(|| WorkError::Corrupt("invalid input key".into()))?;
                        mutations.push(StateMutation::Put {
                            key: format!(
                                "pending_input/{work_id}/{:020}/{:020}",
                                input.cycle_no, input.sequence
                            )
                            .into_bytes(),
                            value: serde_json::to_value(input)?,
                            expected_revision: None,
                        });
                    }
                }
            }
            if !mutations.is_empty() {
                self.state
                    .apply(NAMESPACE, mutations)
                    .map_err(WorkError::Storage)?;
            }
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        self.state
            .apply(
                NAMESPACE,
                vec![StateMutation::Put {
                    key: b"meta/dispatch_indices_v2".to_vec(),
                    value: serde_json::Value::Bool(true),
                    // Startup owns the store exclusively. A previous marker
                    // may have been withdrawn while retaining its tombstone.
                    expected_revision: None,
                }],
            )
            .map_err(WorkError::Storage)
    }

    pub fn get<T: DeserializeOwned>(&self, key: &str) -> WorkResult<Option<Stored<T>>> {
        self.state
            .get(NAMESPACE, key)
            .map_err(WorkError::Storage)?
            .map(|entry| {
                Ok(Stored {
                    value: decode(entry.value)?,
                    revision: entry.revision,
                })
            })
            .transpose()
    }

    pub fn require<T: DeserializeOwned>(&self, key: &str) -> WorkResult<Stored<T>> {
        self.get(key)?.ok_or(WorkError::NotFound)
    }

    pub fn work(&self, id: WorkId) -> WorkResult<WorkState> {
        let stored: Stored<WorkState> = self.require(&work_key(id))?;
        if stored.value.schema_version != SCHEMA_VERSION {
            return Err(WorkError::UnsupportedSchema(stored.value.schema_version));
        }
        if stored.value.work_id != id || stored.value.revision != stored.revision {
            return Err(WorkError::Corrupt(
                "work identity or revision mismatch".into(),
            ));
        }
        Ok(stored.value)
    }

    pub fn spec(&self, id: WorkId, revision: u64) -> WorkResult<WorkSpec> {
        let spec: WorkSpec = self
            .require::<WorkSpec>(&numbered(id, "spec", revision))?
            .value;
        if spec.revision != revision {
            return Err(WorkError::Corrupt("spec revision mismatch".into()));
        }
        Ok(spec)
    }

    pub fn replay(&self, operation: OperationId, digest: &str) -> WorkResult<Option<WorkReceipt>> {
        let Some(stored) = self.get::<OperationRecord>(&operation_key(operation))? else {
            return Ok(None);
        };
        if stored.value.digest != digest {
            return Err(WorkError::IdempotencyConflict);
        }
        // A prior commit may have made the receipt visible but failed its
        // durability acknowledgement. Do not turn that read into success.
        self.state
            .confirm_durable()
            .map_err(|_| WorkError::CommitUnknown { operation })?;
        Ok(Some(stored.value.receipt))
    }

    pub fn commit(
        &self,
        previous: Option<&WorkState>,
        change: &Change,
        operation: OperationId,
        digest: &str,
        reservation: Option<&crate::runtime::run::ReservedRunCommit>,
    ) -> WorkResult<CommitResult> {
        let cursor = self.get::<u64>(CURSOR_KEY)?;
        let next_cursor = cursor
            .as_ref()
            .map_or(0, |c| c.value)
            .checked_add(1)
            .ok_or(WorkError::LimitExceeded)?;
        let mut indexed = change.state.clone();
        if indexed.can_run()
            && previous.is_none_or(|p| !p.can_run() || p.answer_priority != indexed.answer_priority)
        {
            indexed.queue_cursor = next_cursor;
            // Preexisting ready entries come first. A wall-clock adjustment
            // cannot reorder the new entries, even across daemon restarts.
            indexed.queue_sort_group = u64::MAX;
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
                cursor.map_or(0, |c| c.revision),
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
            if let RecordChange::Input(input) = record {
                let key = format!(
                    "pending_input/{}/{:020}/{:020}",
                    work.work_id, input.value.cycle_no, input.value.sequence
                )
                .into_bytes();
                mutations.push(if input.value.status == InputStatus::Pending {
                    StateMutation::Put {
                        key,
                        value: serde_json::to_value(&input.value)?,
                        expected_revision: None,
                    }
                } else {
                    StateMutation::Delete {
                        key,
                        expected_revision: None,
                    }
                });
            }
        }
        if let Some(previous) = previous {
            for key in index_keys(previous) {
                mutations.push(StateMutation::Delete {
                    key: key.into_bytes(),
                    expected_revision: Some(1),
                });
            }
        }
        for key in index_keys(work) {
            mutations.push(put(
                key,
                &IndexEntry {
                    work_id: work.work_id,
                    revision: work.revision,
                },
                0,
            )?);
        }
        let mut mutations: Vec<_> = mutations
            .into_iter()
            .map(|m| mmdb::NamespacedStateMutation::new(NAMESPACE, m))
            .collect();
        let min_version = if work.personal_goal.is_some() || change.records.iter().any(|r|matches!(r, RecordChange::Spec(s) if !s.definition.harness.is_default())) { PERSONAL_AGENT_STORE_VERSION } else if work.conditional_restart || work.queue_cursor != 0 {
            RESTART_STORE_VERSION
        } else if change.records.iter().any(|record| {
            matches!(record, RecordChange::Spec(spec) if super::CodingProject::from_resources(&spec.definition.mandate.resources).is_some())
        }) {
            CODING_STORE_VERSION
        } else {
            SCHEMA_VERSION
        };
        if min_version > SCHEMA_VERSION {
            let stored: Stored<StoreHeader> = self.require(SCHEMA_KEY)?;
            if stored.value.version < min_version {
                let mut header = stored.value;
                header.version = min_version;
                mutations.push(mmdb::NamespacedStateMutation::new(
                    NAMESPACE,
                    put(SCHEMA_KEY.into(), &header, stored.revision)?,
                ));
            }
        }
        mutations.extend(change.child_checkpoint.iter().cloned());
        mutations.extend(self.inbox.prepare_change(self, previous, change)?);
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
                self.inbox.wake();
                Ok(CommitResult::Committed(receipt))
            }
            Err(mmdb::core::Error::StateRevisionConflict {
                key,
                expected,
                actual,
                namespace,
            }) => {
                if namespace == super::inbox::NS {
                    // Reading can race with a work transition. Rebuild only
                    // the projection writes; the work CAS still comes first.
                    Ok(CommitResult::CursorConflict)
                } else if namespace != NAMESPACE {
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

    pub fn list(&self, after: Option<&str>, limit: usize) -> WorkResult<Page<WorkState>> {
        self.index_page("list/all/", after, limit)
    }

    pub fn ready(&self, after: Option<&str>, limit: usize) -> WorkResult<Page<WorkState>> {
        self.index_page("ready/", after, limit)
    }

    pub(super) fn unfinished(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<WorkState>> {
        self.index_page("active/", after, limit)
    }
    pub(super) fn ordinary_ready(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<WorkState>> {
        self.index_page("ordinary/", after, limit)
    }
    pub(super) fn priority_ready(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<WorkState>> {
        self.index_page("priority/", after, limit)
    }

    pub(super) fn index_page(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<WorkState>> {
        let limit = page_size(limit)?;
        // The scan itself is bounded even if every indexed work changes while
        // this page is being read. Consumers merge by work revision.
        let scanned = self.scan(prefix, after, limit + 1)?;
        let entries = scanned.entries;
        let more = entries.len() > limit;
        let selected = &entries[..entries.len().min(limit)];
        let next = if more {
            selected
                .last()
                .map(|e| {
                    String::from_utf8(e.key.clone())
                        .map_err(|_| WorkError::Corrupt("non-text index key".into()))
                })
                .transpose()?
        } else {
            cursor_text(scanned.next_after)?
        };
        let mut items = Vec::new();
        for entry in selected {
            let index: IndexEntry = decode(entry.value.clone())?;
            let work = self.work(index.work_id)?;
            if work.revision == index.revision {
                items.push(work);
            }
        }
        Ok(Page { items, next })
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

fn cursor_text(cursor: Option<Vec<u8>>) -> WorkResult<Option<String>> {
    cursor
        .map(|bytes| {
            String::from_utf8(bytes).map_err(|_| WorkError::Corrupt("non-text work cursor".into()))
        })
        .transpose()
}

fn record_mutation(id: WorkId, record: &RecordChange) -> WorkResult<StateMutation> {
    match record {
        RecordChange::Spec(v) => put(numbered(id, "spec", v.revision), v, 0),
        RecordChange::Cycle(v) => put(numbered(id, "cycle", v.value.number), &v.value, v.revision),
        RecordChange::Input(v) => put(
            numbered(id, "input", v.value.sequence),
            &v.value,
            v.revision,
        ),
        RecordChange::Attention(v) => {
            put(numbered(id, "attention", v.value.id), &v.value, v.revision)
        }
        RecordChange::Assignment(v) => put(
            format!("work/{id}/assignment/{}", v.binding.assignment_id),
            v,
            0,
        ),
        RecordChange::Round(v) => put(round_key(id, &v.value.run_id), &v.value, v.revision),
        RecordChange::Report(v) => put(report_key(id, &v.run_id), v, 0),
        RecordChange::Delivery(v) => put(numbered(id, "delivery", v.version), v, 0),
        RecordChange::ProgressEvidence(v) => put(evidence_key(id, v.cycle_no, &v.source)?, v, 0),
    }
}

fn index_keys(work: &WorkState) -> Vec<String> {
    let suffix = format!(
        "{:020}/{:020}/{}",
        u64::MAX - work.updated_at_ms,
        work.revision,
        work.work_id
    );
    let mut keys = vec![format!("list/all/{suffix}")];
    if let Some(g) = &work.personal_goal {
        keys.push(format!(
            "{}{suffix}",
            super::goal::session_prefix(&g.session)
        ));
    }
    if let Some(due) = work.scheduled_at() {
        keys.push(format!("goals/due/{due:020}/{suffix}"));
    }
    if work.active_run.is_some() {
        keys.push(format!("active/{suffix}"));
    }
    if work.attention.is_some() && work.outcome.is_none() {
        keys.push(format!("attention/{suffix}"));
    }
    if work.can_run() {
        // Entering the class fixes its FIFO position. The revision suffix
        // keeps the per-transition index CAS independent of prior keys.
        let group = if work.queue_cursor == 0 {
            work.updated_at_ms
        } else {
            work.queue_sort_group
        };
        let key = if work.queue_cursor == 0 {
            format!("{group:020}/{:020}/{}", work.revision, work.work_id)
        } else {
            format!(
                "{group:020}/{:020}/{:020}/{}",
                work.queue_cursor, work.revision, work.work_id
            )
        };
        keys.push(format!("ready/{key}"));
        if work.answer_priority {
            keys.push(format!("priority/{key}"));
        } else if work.queue_cursor != 0 {
            keys.push(format!("ordinary/{key}"));
        }
    }
    keys
}

pub(crate) fn work_key(id: WorkId) -> String {
    format!("work/{id}/current")
}
pub(crate) fn numbered(id: WorkId, kind: &str, number: u64) -> String {
    format!("work/{id}/{kind}/{number:020}")
}
pub(crate) fn round_key(id: WorkId, run: &str) -> String {
    format!("work/{id}/round/{run}")
}
pub(crate) fn report_key(id: WorkId, run: &str) -> String {
    format!("work/{id}/report/{run}")
}
pub(crate) fn evidence_key(
    id: WorkId,
    cycle: u64,
    pin: &mmdb::context::RecordPin,
) -> WorkResult<String> {
    let digest = blake3::hash(&serde_json::to_vec(pin)?).to_hex();
    Ok(format!("work/{id}/evidence/{cycle:020}/{digest}"))
}
fn operation_key(id: OperationId) -> String {
    format!("operation/{id}")
}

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

fn page_size(limit: usize) -> WorkResult<usize> {
    match limit {
        0 => Ok(DEFAULT_PAGE_SIZE),
        1..=MAX_PAGE_SIZE => Ok(limit),
        _ => Err(WorkError::LimitExceeded),
    }
}

pub(super) fn harness_guard_key(id: WorkId) -> String {
    format!("dispatch_guard/{id}")
}

/// Read the fence before examining authority. Any Work change between these
/// reads and the caller's commit invalidates its compare-and-swap.
pub(crate) fn harness_dispatch_guard(
    state: &StateStore,
    binding: miumiu_core::WorkBinding,
    run_id: &str,
) -> anyhow::Result<mmdb::NamespacedStateMutation> {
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
    // The active segment is created together with the unique claim. A
    // reservation alone (which already has a RunID) must never be dispatched.
    let active = state
        .get(NAMESPACE, super::usage::segment_key(id, run_id))?
        .ok_or(WorkError::StaleExecution)?;
    let active: super::usage::ActiveSegment = serde_json::from_value(active.value)?;
    anyhow::ensure!(
        work.binding() == Some(binding)
            && work.active_run.as_deref() == Some(run_id)
            && round.binding == binding
            && round.run_id == run_id
            && work.spec_revision == round.spec_revision
            && work.control_revision == round.control_revision
            && work.pause.is_none()
            && work.outcome.is_none()
            && work.recovery.is_empty()
            && !work.execution_sealed
            && !work.stop_requested
            && active.run_id == run_id
            && active.elapsed_ms.is_none()
            && matches!(round.status, RoundStatus::Reserved | RoundStatus::Delivered),
        WorkError::StaleExecution
    );
    Ok(mmdb::NamespacedStateMutation::new(
        NAMESPACE,
        StateMutation::Put {
            key: key.into_bytes(),
            value: serde_json::Value::Null,
            expected_revision: Some(revision),
        },
    ))
}

/// A result remains evidence even after Work changes. Capture whether it is
/// eligible to propose delivery and fence that observation in the same commit
/// as the attempt outcome. The Work domain validates again before publishing.
pub(crate) fn harness_result_guard(
    state: &StateStore,
    binding: miumiu_core::WorkBinding,
    run_id: &str,
) -> anyhow::Result<(mmdb::NamespacedStateMutation, bool)> {
    let id = binding.work_id;
    let key = harness_guard_key(id);
    let revision = state.get(NAMESPACE, &key)?.map_or(0, |r| r.revision);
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
    let applicable = work.binding() == Some(binding)
        && work.active_run.as_deref() == Some(run_id)
        && round.binding == binding
        && round.run_id == run_id
        && work.spec_revision == round.spec_revision
        && work.control_revision == round.control_revision
        && work.pause.is_none()
        && work.outcome.is_none()
        && work.recovery.is_empty()
        && !work.stop_requested
        && matches!(round.status, RoundStatus::Delivered);
    Ok((
        mmdb::NamespacedStateMutation::new(
            NAMESPACE,
            StateMutation::Put {
                key: key.into_bytes(),
                value: serde_json::Value::Null,
                expected_revision: Some(revision),
            },
        ),
        applicable,
    ))
}
