//! Original text lives in MMDB. This journal only retains bounded replay
//! material until the exact MMDB receipt and ownership index are durable.
use super::{contracts::*, engine::now_ms, WorkEngine};
use miumiu_core::{WorkBinding, WorkId};
use mmdb::{
    context::*,
    native_memory::{Actor, EraId, OperationId, Scope},
    StateMutation,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

pub const MAX_BODY_BYTES: usize = 1024 * 1024;
pub const BODY_PAGE_BYTES: usize = 64 * 1024;
const NS: &str = "runtime.work_content_v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentKind {
    Input,
    Source {
        location: String,
        truncated: bool,
    },
    Artifact {
        artifact_id: String,
        version: u64,
        title: String,
    },
    Report,
    Note,
    Relation {
        from: RecordPin,
        to: RecordPin,
        name: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentRecord {
    pub pin: RecordPin,
    pub work_id: Option<WorkId>,
    pub binding: Option<WorkBinding>,
    pub run_id: Option<String>,
    pub kind: ContentKind,
    pub sha256: String,
    pub bytes: usize,
    pub sources: Vec<RecordPin>,
    pub saved_at_ms: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct ContentIntent {
    era: EraId,
    digest: String,
    operation: OperationId,
    access: ContextAccess,
    input: HistoryInput,
    work_id: Option<WorkId>,
    binding: Option<WorkBinding>,
    kind: ContentKind,
    body: String,
}

#[derive(Serialize, Deserialize)]
struct ContentReceipt {
    digest: String,
    record: ContentRecord,
}

pub(crate) struct SaveContent {
    pub identity: String,
    pub work_id: Option<WorkId>,
    pub binding: Option<WorkBinding>,
    pub run_id: Option<String>,
    pub kind: ContentKind,
    pub body: String,
    pub sources: Vec<RecordPin>,
}

pub(crate) struct WorkContext {
    pub engine: Arc<WorkEngine>,
    write: Mutex<()>,
    #[cfg(test)]
    pub fail_after_mmdb: std::sync::atomic::AtomicBool,
}

impl WorkContext {
    pub fn new(engine: Arc<WorkEngine>) -> Self {
        Self {
            engine,
            write: Mutex::new(()),
            #[cfg(test)]
            fail_after_mmdb: false.into(),
        }
    }

    pub(super) fn matches_receipt(&self, identity: &str, pin: &RecordPin) -> WorkResult<bool> {
        let Some(entry) = self
            .engine
            .store
            .state
            .get(NS, format!("receipt/{}", operation(identity)))
            .map_err(WorkError::Storage)?
        else {
            return Ok(false);
        };
        let receipt: ContentReceipt = serde_json::from_value(entry.value)?;
        Ok(receipt.record.pin == *pin)
    }

    pub fn save(&self, request: SaveContent) -> WorkResult<ContentRecord> {
        if request.body.is_empty()
            || request.body.len() > MAX_BODY_BYTES
            || request.sources.len() > MAX_CONTEXT_SOURCES
        {
            return Err(WorkError::LimitExceeded);
        }
        if request.identity.is_empty() || request.identity.len() > 512 {
            return Err(WorkError::Invalid("invalid content identity"));
        }
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let operation = operation(&request.identity);
        let digest = hash(&serde_json::to_vec(&(
            request.work_id,
            request.binding,
            &request.run_id,
            &request.kind,
            &request.body,
            &request.sources,
        ))?);
        let key = format!("receipt/{operation}");
        if let Some(entry) = self
            .engine
            .store
            .state
            .get(NS, &key)
            .map_err(WorkError::Storage)?
        {
            let receipt: ContentReceipt = serde_json::from_value(entry.value)?;
            if receipt.digest != digest {
                return Err(WorkError::IdempotencyConflict);
            }
            self.engine
                .store
                .state
                .confirm_durable()
                .map_err(|_| WorkError::CommitUnknown { operation })?;
            self.validate(&receipt.record.pin)?;
            return Ok(receipt.record);
        }
        if self
            .engine
            .store
            .state
            .get(NS, format!("invalid/{operation}"))
            .map_err(WorkError::Storage)?
            .is_some()
        {
            return Err(WorkError::Blocked(
                "content belongs to a cleared context era",
            ));
        }
        if let (
            Some(id),
            ContentKind::Artifact {
                artifact_id,
                version,
                ..
            },
        ) = (request.work_id, &request.kind)
        {
            if self
                .engine
                .store
                .state
                .get(NS, artifact_key(id, artifact_id, *version)?)
                .map_err(WorkError::Storage)?
                .is_some()
            {
                return Err(WorkError::Invalid("artifact version already exists"));
            }
        }
        let pending_key = format!("pending/{operation}");
        let pending = self
            .engine
            .store
            .state
            .get(NS, &pending_key)
            .map_err(WorkError::Storage)?;
        let (intent, revision) = if let Some(pending) = pending {
            let intent: ContentIntent = serde_json::from_value(pending.value)?;
            if intent.digest != digest {
                return Err(WorkError::IdempotencyConflict);
            }
            (intent, pending.revision)
        } else {
            let mut access = self.engine.access.clone();
            access.actor = if request.kind == ContentKind::Input {
                Actor::User
            } else {
                Actor::System
            };
            access.run = request.run_id;
            // Content originals have their own history, separate from the
            // worker conversation. They cannot manufacture tool/run receipts.
            let session = self
                .engine
                .runtime
                .internal_session(session_purpose(request.work_id))
                .map_err(|error| WorkError::Corrupt(error.to_string()))?;
            access.session = Some(session.clone());
            let intent = ContentIntent {
                era: self.engine.context.era_id(),
                digest,
                operation,
                access,
                input: HistoryInput {
                    sources: request.sources,
                    session,
                    event_id: operation.to_string(),
                    scope: Scope::Personal,
                    kind: if request.kind == ContentKind::Input {
                        HistoryKind::UserMessage
                    } else {
                        HistoryKind::Notice
                    },
                    media_type: "text/plain; charset=utf-8".into(),
                    occurred_at_ms: now_ms() as i64,
                    expected_sequence: None,
                },
                work_id: request.work_id,
                binding: request.binding,
                kind: request.kind,
                body: request.body,
            };
            let mut writes = vec![put(pending_key.clone(), &intent, 0)?];
            if let (
                Some(id),
                ContentKind::Artifact {
                    artifact_id,
                    version,
                    ..
                },
            ) = (intent.work_id, &intent.kind)
            {
                let key = format!("artifact-head/{id}/{artifact_id}");
                let head = self
                    .engine
                    .store
                    .state
                    .get(NS, &key)
                    .map_err(WorkError::Storage)?;
                if let Some(head) = &head {
                    let previous: u64 = serde_json::from_value(head.value.clone())?;
                    if *version <= previous {
                        return Err(WorkError::Invalid("artifact version must increase"));
                    }
                }
                writes.push(put(key, version, head.map_or(0, |h| h.revision))?);
            }
            self.engine
                .store
                .state
                .apply(NS, writes)
                .map_err(|_| WorkError::CommitUnknown { operation })?;
            (intent, 1)
        };
        self.finish(&intent, revision)
    }

    fn finish(&self, intent: &ContentIntent, revision: u64) -> WorkResult<ContentRecord> {
        if intent.era != self.engine.context.era_id() {
            return Err(WorkError::Blocked(
                "content belongs to a cleared context era",
            ));
        }
        self.engine
            .runtime
            .claim_internal_session(&intent.input.session, session_purpose(intent.work_id))
            .map_err(|error| WorkError::Corrupt(error.to_string()))?;
        let context = self
            .engine
            .context
            .context(intent.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let receipt = match &intent.kind {
            ContentKind::Note | ContentKind::Relation { .. } => {
                let mut definition = TypeDefinition::note(Scope::Personal);
                definition.name = "miumiu.work.note".into();
                if matches!(intent.kind, ContentKind::Relation { .. }) {
                    definition.name = "miumiu.work.relation".into();
                    definition.kind = TypeKind::Relation {
                        from_types: vec![],
                        to_types: vec![],
                    };
                }
                // Type registration belongs to the application, not the run
                // writing this inference. MMDB includes provenance in its
                // idempotency digest, so a global type operation must have
                // stable provenance across different root and worker runs.
                let catalog = self
                    .engine
                    .context
                    .context(self.engine.access.clone())
                    .map_err(WorkError::SourceUnavailable)?;
                let type_pin = catalog
                    .define_type(
                        operation(&format!("type/v2/{}", definition.name)),
                        definition,
                    )
                    .map_err(WorkError::SourceUnavailable)?
                    .pin;
                let properties = [(
                    "text".into(),
                    serde_json::Value::String(intent.body.clone()),
                )]
                .into_iter()
                .collect();
                let temporal =
                    mmdb::native_memory::TemporalFacts::observed_at(intent.input.occurred_at_ms);
                match &intent.kind {
                    ContentKind::Relation { from, to, .. } => context.save_relation(
                        intent.operation,
                        RelationInput {
                            type_pin,
                            scope: Scope::Personal,
                            from: from.record.clone(),
                            to: to.record.clone(),
                            properties,
                            sources: intent.input.sources.clone(),
                            information: InformationKind::Inference,
                            temporal,
                        },
                    ),
                    _ => context.save_object(
                        intent.operation,
                        ObjectInput {
                            type_pin,
                            scope: Scope::Personal,
                            properties,
                            sources: intent.input.sources.clone(),
                            information: InformationKind::Inference,
                            temporal,
                        },
                    ),
                }
                .map_err(WorkError::SourceUnavailable)?
            }
            _ => context
                .append_history(
                    intent.operation,
                    intent.input.clone(),
                    intent.body.as_bytes(),
                )
                .map_err(WorkError::SourceUnavailable)?,
        };
        #[cfg(test)]
        if self
            .fail_after_mmdb
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(WorkError::CommitUnknown {
                operation: intent.operation,
            });
        }
        let payload = match intent.kind {
            ContentKind::Note | ContentKind::Relation { .. } => {
                serde_json::to_vec(&serde_json::json!({"text":intent.body}))?
            }
            _ => intent.body.as_bytes().to_vec(),
        };
        let record = ContentRecord {
            pin: receipt.pin,
            work_id: intent.work_id,
            binding: intent.binding,
            run_id: intent.access.run.clone(),
            kind: intent.kind.clone(),
            sha256: hash(&payload),
            bytes: payload.len(),
            sources: intent.input.sources.clone(),
            saved_at_ms: intent.input.occurred_at_ms as u64,
        };
        let mut writes = vec![
            put(
                format!("receipt/{}", intent.operation),
                &ContentReceipt {
                    digest: intent.digest.clone(),
                    record: record.clone(),
                },
                0,
            )?,
            put(pin_key(&record.pin)?, &record, 0)?,
            StateMutation::Delete {
                key: format!("pending/{}", intent.operation).into_bytes(),
                expected_revision: Some(revision),
            },
        ];
        if let Some(id) = record.work_id {
            writes.push(put(owner_key(id, &record.pin)?, &record.pin, 0)?);
        }
        if let (
            Some(id),
            ContentKind::Artifact {
                artifact_id,
                version,
                ..
            },
        ) = (record.work_id, &record.kind)
        {
            writes.push(put(
                artifact_key(id, artifact_id, *version)?,
                &record.pin,
                0,
            )?);
        }
        let _guard = context
            .validate_current_guard(std::slice::from_ref(&record.pin), None, None)
            .map_err(WorkError::SourceUnavailable)?;
        self.engine
            .store
            .state
            .apply(NS, writes)
            .map_err(|_| WorkError::CommitUnknown {
                operation: intent.operation,
            })?;
        Ok(record)
    }

    /// Recovery only restores saved text and ownership, never executes a model
    /// or interprets a saved report as a successful execution.
    pub fn recover(&self) -> WorkResult<()> {
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        Self::prepare_session_ownership(
            &self.engine.runtime,
            &self.engine.context,
            &self.engine.access.owner,
        )?;
        let mut after = None;
        loop {
            let page = self
                .engine
                .store
                .state
                .scan_page_after(NS, "pending/", after.as_deref(), 50, 200)
                .map_err(WorkError::Storage)?;
            for entry in page.entries {
                let intent: ContentIntent = serde_json::from_value(entry.value)?;
                if intent.era == self.engine.context.era_id() {
                    self.finish(&intent, entry.revision)?;
                } else {
                    // Keep the digest as an invalidation receipt, but erase the
                    // old replay payload so reset can never resurrect it.
                    self.engine
                        .store
                        .state
                        .apply(
                            NS,
                            vec![
                                put(format!("invalid/{}", intent.operation), &intent.digest, 0)?,
                                StateMutation::Delete {
                                    key: entry.key,
                                    expected_revision: Some(entry.revision),
                                },
                            ],
                        )
                        .map_err(WorkError::Storage)?;
                }
            }
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Startup catalog preparation precedes ordinary-chat recovery, including
    /// when work execution is disabled. Reads exact saved-content receipts;
    /// never changes originals, claims established chats, or starts work.
    pub(crate) fn prepare_session_ownership(
        runtime: &crate::runtime::store::RuntimeStore,
        database: &mmdb::native_memory::MemoryDatabase,
        owner: &str,
    ) -> WorkResult<()> {
        #[derive(Default, Serialize, Deserialize)]
        struct Progress {
            after: Option<Vec<u8>>,
            done: bool,
        }
        const KEY: &str = "meta/session_purposes_v1";
        let state = runtime.shared_state();
        loop {
            let saved = state.get(NS, KEY).map_err(WorkError::Storage)?;
            let mut progress: Progress = saved
                .as_ref()
                .map(|e| serde_json::from_value(e.value.clone()))
                .transpose()?
                .unwrap_or_default();
            if progress.done {
                return Ok(());
            }
            let page = state
                .scan_page_after(NS, "receipt/", progress.after.as_deref(), 50, 200)
                .map_err(WorkError::Storage)?;
            let context = database
                .context(ContextAccess::new(owner, Actor::System))
                .map_err(WorkError::SourceUnavailable)?;
            for row in page.entries {
                // Adopted human input has a pin index, but no WorkContext write
                // receipt. It must remain an ordinary human conversation.
                let receipt: ContentReceipt = serde_json::from_value(row.value)?;
                match context.inspect_header(&receipt.record.pin) {
                    Ok(header) => {
                        if let Some(history) = header.history {
                            runtime
                                .backfill_internal_session(
                                    &history.session,
                                    session_purpose(receipt.record.work_id),
                                )
                                .map_err(|error| WorkError::Corrupt(error.to_string()))?;
                        }
                    }
                    Err(
                        ContextError::NotFound(_)
                        | ContextError::Unavailable(_)
                        | ContextError::AccessDenied,
                    ) => {}
                    Err(error) => return Err(WorkError::SourceUnavailable(error)),
                }
            }
            progress.done = page.next_after.is_none();
            progress.after = page.next_after;
            state
                .apply(
                    NS,
                    vec![put(KEY.into(), &progress, saved.map_or(0, |v| v.revision))?],
                )
                .map_err(WorkError::Storage)?;
        }
    }

    /// Index an existing canonical human record without copying or relabeling
    /// its history. Work reads retain that exact original and its withdrawal.
    pub(super) fn adopt_input(&self, pin: &RecordPin) -> WorkResult<()> {
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        self.validate(pin)?;
        let key = pin_key(pin)?;
        if self
            .engine
            .store
            .state
            .get(NS, &key)
            .map_err(WorkError::Storage)?
            .is_some()
        {
            return self
                .engine
                .store
                .state
                .confirm_durable()
                .map_err(WorkError::Storage);
        }
        let context = self
            .engine
            .context
            .context(self.engine.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let header = context
            .inspect_header(pin)
            .map_err(WorkError::SourceUnavailable)?;
        if !header
            .history
            .as_ref()
            .is_some_and(|h| h.kind == HistoryKind::UserMessage)
        {
            return Err(WorkError::Unauthorized);
        }
        if header.payload.bytes > MAX_BODY_BYTES as u64 {
            return Err(WorkError::LimitExceeded);
        }
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let page = context
                .read_payload(pin, offset, BODY_PAGE_BYTES)
                .map_err(WorkError::SourceUnavailable)?;
            bytes.extend_from_slice(&page.bytes);
            match page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        let record = ContentRecord {
            pin: pin.clone(),
            work_id: None,
            binding: None,
            run_id: header.provenance.run,
            kind: ContentKind::Input,
            sha256: hash(&bytes),
            bytes: bytes.len(),
            sources: header.sources,
            saved_at_ms: header.recorded_at_ms.max(0) as u64,
        };
        let _valid = context
            .validate_current_guard(std::slice::from_ref(pin), None, None)
            .map_err(WorkError::SourceUnavailable)?;
        self.engine
            .store
            .state
            .apply(NS, vec![put(key, &record, 0)?])
            .map_err(WorkError::Storage)
    }

    pub fn associate(&self, work: WorkId, pin: &RecordPin) -> WorkResult<()> {
        self.engine.store.work(work)?;
        self.validate(pin)?;
        let key = owner_key(work, pin)?;
        if self
            .engine
            .store
            .state
            .get(NS, &key)
            .map_err(WorkError::Storage)?
            .is_some()
        {
            return self
                .engine
                .store
                .state
                .confirm_durable()
                .map_err(WorkError::Storage);
        }
        self.engine
            .store
            .state
            .apply(NS, vec![put(key, pin, 0)?])
            .map_err(WorkError::Storage)
    }

    pub fn owned(&self, work: WorkId, pin: &RecordPin) -> WorkResult<ContentRecord> {
        if self
            .engine
            .store
            .state
            .get(NS, owner_key(work, pin)?)
            .map_err(WorkError::Storage)?
            .is_none()
        {
            return Err(WorkError::Unauthorized);
        }
        self.validate(pin)?;
        let entry = self
            .engine
            .store
            .state
            .get(NS, pin_key(pin)?)
            .map_err(WorkError::Storage)?
            .ok_or(WorkError::NotFound)?;
        Ok(serde_json::from_value(entry.value)?)
    }

    pub fn artifact(&self, work: WorkId, id: &str, version: u64) -> WorkResult<ContentRecord> {
        let entry = self
            .engine
            .store
            .state
            .get(NS, artifact_key(work, id, version)?)
            .map_err(WorkError::Storage)?
            .ok_or(WorkError::NotFound)?;
        self.owned(work, &serde_json::from_value(entry.value)?)
    }

    pub fn read(
        &self,
        work: WorkId,
        pin: &RecordPin,
        offset: u64,
        limit: usize,
    ) -> WorkResult<PayloadPage> {
        if limit == 0 || limit > BODY_PAGE_BYTES {
            return Err(WorkError::LimitExceeded);
        }
        self.owned(work, pin)?;
        self.engine
            .context
            .context(self.engine.access.clone())
            .map_err(WorkError::SourceUnavailable)?
            .read_payload(pin, offset, limit)
            .map_err(WorkError::SourceUnavailable)
    }

    pub fn list(
        &self,
        work: WorkId,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<ContentRecord>> {
        self.list_index(work, &format!("owner/{work}/"), after, limit)
    }

    pub fn artifacts(
        &self,
        work: WorkId,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<ContentRecord>> {
        self.engine.store.work(work)?;
        self.list_index(work, &format!("artifact/{work}/"), after, limit)
    }

    fn list_index(
        &self,
        work: WorkId,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<ContentRecord>> {
        let limit = if limit == 0 { DEFAULT_PAGE_SIZE } else { limit };
        if limit > MAX_PAGE_SIZE {
            return Err(WorkError::LimitExceeded);
        }
        if after.is_some_and(|a| !a.starts_with(prefix) || a.len() > 512) {
            return Err(WorkError::Invalid("invalid content cursor"));
        }
        let page = self
            .engine
            .store
            .state
            .scan_page_after(NS, prefix, after.map(str::as_bytes), limit, 512)
            .map_err(WorkError::Storage)?;
        let mut items = Vec::new();
        for entry in page.entries {
            let pin = serde_json::from_value(entry.value)?;
            match self.owned(work, &pin) {
                Ok(record) => items.push(record),
                Err(WorkError::SourceUnavailable(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let next = page
            .next_after
            .map(String::from_utf8)
            .transpose()
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        Ok(Page { items, next })
    }

    pub(super) fn validate(&self, pin: &RecordPin) -> WorkResult<()> {
        self.engine
            .context
            .context(self.engine.access.clone())
            .map_err(WorkError::SourceUnavailable)?
            .validate_current(std::slice::from_ref(pin), None)
            .map_err(WorkError::SourceUnavailable)
    }
}

pub(super) fn operation(identity: &str) -> OperationId {
    let digest = blake3::hash(format!("miumiu.work.content.v1\0{identity}").as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    OperationId(ulid::Ulid::from_bytes(bytes))
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn pin_key(pin: &RecordPin) -> WorkResult<String> {
    Ok(format!("pin/{}", hash(&serde_json::to_vec(pin)?)))
}
fn owner_key(work: WorkId, pin: &RecordPin) -> WorkResult<String> {
    Ok(format!("owner/{work}/{}", hash(&serde_json::to_vec(pin)?)))
}
fn artifact_key(work: WorkId, id: &str, version: u64) -> WorkResult<String> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || version == 0
    {
        return Err(WorkError::Invalid("invalid artifact identity or version"));
    }
    Ok(format!("artifact/{work}/{id}/{version:020}"))
}
pub(super) fn put(key: String, value: &impl Serialize, revision: u64) -> WorkResult<StateMutation> {
    Ok(StateMutation::Put {
        key: key.into_bytes(),
        value: serde_json::to_value(value)?,
        expected_revision: Some(revision),
    })
}

fn session_purpose(work: Option<WorkId>) -> crate::runtime::store::InternalSessionPurpose {
    match work {
        Some(work_id) => crate::runtime::store::InternalSessionPurpose::WorkContent { work_id },
        None => crate::runtime::store::InternalSessionPurpose::WorkIntake,
    }
}
