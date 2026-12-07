//! Original text and artifacts live in MMDB; this module indexes receipts and work ownership.
use super::{contracts::*, engine::now_ms, store::WorkStore};
use crate::runtime::store::RuntimeStore;
use miumiu_core::{WorkBinding, WorkId};
use mmdb::{
    context::*,
    native_memory::{Actor, MemoryDatabase, OperationId, Scope, TemporalFacts},
    StateMutation,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, OnceLock};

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
    pub store: WorkStore,
    runtime: Arc<RuntimeStore>,
    database: Arc<MemoryDatabase>,
    access: ContextAccess,
    note_type: OnceLock<RecordPin>,
    write: Mutex<()>,
}

impl WorkContext {
    pub fn new(
        store: WorkStore,
        runtime: Arc<RuntimeStore>,
        database: Arc<MemoryDatabase>,
        access: ContextAccess,
    ) -> Self {
        Self {
            store,
            runtime,
            database,
            access,
            note_type: OnceLock::new(),
            write: Mutex::new(()),
        }
    }

    pub(super) fn matches_receipt(&self, identity: &str, pin: &RecordPin) -> WorkResult<bool> {
        let Some(entry) = self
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

    fn note_type_pin(&self) -> WorkResult<RecordPin> {
        if let Some(pin) = self.note_type.get() {
            return Ok(pin.clone());
        }
        let mut definition = TypeDefinition::note(Scope::Personal);
        definition.name = "miumiu.work.note".into();
        let pin = self
            .database
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?
            .define_type(
                operation(&format!("type/v2/{}", definition.name)),
                definition,
            )
            .map_err(WorkError::SourceUnavailable)?
            .pin;
        let _ = self.note_type.set(pin.clone());
        Ok(pin)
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
        if let Some(entry) = self.store.state.get(NS, &key).map_err(WorkError::Storage)? {
            let receipt: ContentReceipt = serde_json::from_value(entry.value)?;
            if receipt.digest != digest {
                return Err(WorkError::IdempotencyConflict);
            }
            self.store
                .state
                .confirm_durable()
                .map_err(|_| WorkError::CommitUnknown { operation })?;
            self.validate(&receipt.record.pin)?;
            return Ok(receipt.record);
        }
        let mut head_write = None;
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
                .store
                .state
                .get(NS, artifact_key(id, artifact_id, *version)?)
                .map_err(WorkError::Storage)?
                .is_some()
            {
                return Err(WorkError::Invalid("artifact version already exists"));
            }
            let head_key = format!("artifact-head/{id}/{artifact_id}");
            let head = self
                .store
                .state
                .get(NS, &head_key)
                .map_err(WorkError::Storage)?;
            if let Some(head) = &head {
                let previous: u64 = serde_json::from_value(head.value.clone())?;
                if *version <= previous {
                    return Err(WorkError::Invalid("artifact version must increase"));
                }
            }
            head_write = Some(put(head_key, version, head.map_or(0, |h| h.revision))?);
        }
        let mut access = self.access.clone();
        access.actor = if request.kind == ContentKind::Input {
            Actor::User
        } else {
            Actor::System
        };
        access.run = request.run_id.clone();
        let purpose = session_purpose(request.work_id);
        let session = self
            .runtime
            .internal_session(purpose.clone())
            .map_err(|error| WorkError::Corrupt(error.to_string()))?;
        self.runtime
            .claim_internal_session(&session, purpose)
            .map_err(|error| WorkError::Corrupt(error.to_string()))?;
        access.session = Some(session.clone());
        let occurred_at_ms = now_ms() as i64;
        let context = self
            .database
            .context(access)
            .map_err(WorkError::SourceUnavailable)?;
        let receipt = match &request.kind {
            ContentKind::Note => {
                let type_pin = self.note_type_pin()?;
                let properties = [(
                    "text".into(),
                    serde_json::Value::String(request.body.clone()),
                )]
                .into_iter()
                .collect();
                context
                    .save_object(
                        operation,
                        ObjectInput {
                            type_pin,
                            scope: Scope::Personal,
                            properties,
                            sources: request.sources.clone(),
                            information: InformationKind::Inference,
                            temporal: TemporalFacts::observed_at(occurred_at_ms),
                        },
                    )
                    .map_err(WorkError::SourceUnavailable)?
            }
            _ => context
                .append_history(
                    operation,
                    HistoryInput {
                        sources: request.sources.clone(),
                        session,
                        event_id: operation.to_string(),
                        scope: Scope::Personal,
                        kind: if request.kind == ContentKind::Input {
                            HistoryKind::UserMessage
                        } else {
                            HistoryKind::Notice
                        },
                        media_type: "text/plain; charset=utf-8".into(),
                        occurred_at_ms,
                        expected_sequence: None,
                    },
                    request.body.as_bytes(),
                )
                .map_err(WorkError::SourceUnavailable)?,
        };
        let payload = match request.kind {
            ContentKind::Note => serde_json::to_vec(&serde_json::json!({"text": request.body}))?,
            _ => request.body.as_bytes().to_vec(),
        };
        let record = ContentRecord {
            pin: receipt.pin,
            work_id: request.work_id,
            binding: request.binding,
            run_id: request.run_id,
            kind: request.kind,
            sha256: hash(&payload),
            bytes: payload.len(),
            sources: request.sources,
            saved_at_ms: occurred_at_ms as u64,
        };
        let mut writes = vec![put(
            key,
            &ContentReceipt {
                digest,
                record: record.clone(),
            },
            0,
        )?];
        if let Some(id) = record.work_id {
            let owner = owner_key(id, &record.pin)?;
            let rev = self
                .store
                .state
                .get(NS, &owner)
                .map_err(WorkError::Storage)?
                .map_or(0, |e| e.revision);
            writes.push(put(owner, &record, rev)?);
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
            if let Some(head) = head_write {
                writes.push(head);
            }
        }
        let _guard = context
            .validate_current_guard(std::slice::from_ref(&record.pin), None, None)
            .map_err(WorkError::SourceUnavailable)?;
        self.store
            .state
            .apply(NS, writes)
            .map_err(|_| WorkError::CommitUnknown { operation })?;
        Ok(record)
    }

    /// Associate a previously saved record (e.g., an intake original or a related
    /// work's artifact) with this Work's ownership index.
    pub(super) fn associate_record(&self, work: WorkId, record: &ContentRecord) -> WorkResult<()> {
        self.store.work(work)?;
        self.validate(&record.pin)?;
        let key = owner_key(work, &record.pin)?;
        if self
            .store
            .state
            .get(NS, &key)
            .map_err(WorkError::Storage)?
            .is_some()
        {
            return self.store.state.confirm_durable().map_err(WorkError::Storage);
        }
        let mut owned = record.clone();
        owned.work_id = Some(work);
        self.store
            .state
            .apply(NS, vec![put(key, &owned, 0)?])
            .map_err(WorkError::Storage)
    }

    /// Index an existing canonical human record without copying or relabeling
    /// its history. Work reads retain that exact original and its withdrawal.
    pub(super) fn adopt_input(&self, work: WorkId, pin: &RecordPin) -> WorkResult<()> {
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        self.validate(pin)?;
        let key = owner_key(work, pin)?;
        if self
            .store
            .state
            .get(NS, &key)
            .map_err(WorkError::Storage)?
            .is_some()
        {
            return self.store.state.confirm_durable().map_err(WorkError::Storage);
        }
        let context = self
            .database
            .context(self.access.clone())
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
            work_id: Some(work),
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
        self.store
            .state
            .apply(NS, vec![put(key, &record, 0)?])
            .map_err(WorkError::Storage)
    }

    pub fn owned(&self, work: WorkId, pin: &RecordPin) -> WorkResult<ContentRecord> {
        let entry = self
            .store
            .state
            .get(NS, owner_key(work, pin)?)
            .map_err(WorkError::Storage)?
            .ok_or(WorkError::Unauthorized)?;
        self.validate(pin)?;
        Ok(serde_json::from_value(entry.value)?)
    }

    pub fn artifact(&self, work: WorkId, id: &str, version: u64) -> WorkResult<ContentRecord> {
        let entry = self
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
        self.database
            .context(self.access.clone())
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
        self.list_index(&format!("owner/{work}/"), after, limit, |value| {
            let record: ContentRecord = serde_json::from_value(value)?;
            self.validate(&record.pin)?;
            Ok(record)
        })
    }

    pub fn artifacts(
        &self,
        work: WorkId,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<ContentRecord>> {
        self.store.work(work)?;
        self.list_index(&format!("artifact/{work}/"), after, limit, |value| {
            self.owned(work, &serde_json::from_value(value)?)
        })
    }

    fn list_index(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
        mut load: impl FnMut(serde_json::Value) -> WorkResult<ContentRecord>,
    ) -> WorkResult<Page<ContentRecord>> {
        let limit = if limit == 0 { DEFAULT_PAGE_SIZE } else { limit };
        if limit > MAX_PAGE_SIZE {
            return Err(WorkError::LimitExceeded);
        }
        if after.is_some_and(|a| !a.starts_with(prefix) || a.len() > 512) {
            return Err(WorkError::Invalid("invalid content cursor"));
        }
        let page = self
            .store
            .state
            .scan_page_after(NS, prefix, after.map(str::as_bytes), limit, 512)
            .map_err(WorkError::Storage)?;
        let mut items = Vec::new();
        for entry in page.entries {
            match load(entry.value) {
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
        self.database
            .context(self.access.clone())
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
