use crate::{Actor, EraId, OperationId, RecordState, Scope, TemporalFacts};
use super::*;
use crate::record_table::{Head, RecordKey};
use serde::{de::DeserializeOwned, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use ulid::Ulid;

pub(crate) const TAG_TYPE_NAME: u8 = 1;
pub(crate) const TAG_ACTION_NAME: u8 = 2;
pub(crate) const TAG_OPERATION: u8 = 3;
pub(crate) const TAG_HISTORY_ORDER: u8 = 4;
pub(crate) const TAG_HISTORY_HEAD: u8 = 5;
pub(crate) const TAG_EVENT: u8 = 6;
pub(crate) const TAG_CALL: u8 = 7;
pub(crate) const TAG_RESULT: u8 = 8;
/// The database's own era and digest key; `database.rs` owns its value.
pub(crate) const TAG_DATABASE_METADATA: u8 = 9;
pub(crate) const TAG_MESSAGE: u8 = 10;
pub(crate) const TAG_CHECKPOINT: u8 = 11;
pub(crate) const TAG_AVAILABILITY_EPOCH: u8 = 12;
pub(crate) const TAG_REDACTION_EPOCH: u8 = 13;
pub(crate) const TAG_OPEN_TURN: u8 = 14;
pub(crate) const TAG_TURN: u8 = 15;
pub(crate) const TAG_TURN_CALL: u8 = 16;
pub(crate) const TAG_SESSION_SWEEP: u8 = 17;
pub(crate) const TAG_SESSION_CHECKPOINT: u8 = 18;
pub(crate) const TAG_MEMORY_SOURCE_SESSION: u8 = 19;
pub(crate) const TAG_MEMORY_ORDER: u8 = 20;

#[derive(Clone, Copy)]
pub(crate) enum EvidenceView<'a> {
    Historical,
    Current { revising: Option<&'a ContextRef> },
}

pub(crate) fn validate_name(value: &str, label: &str) -> ContextResult<()> {
    if value.trim().is_empty()
        || value.len() > MAX_CONTEXT_NAME_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(ContextError::InvalidInput(format!(
            "{label} must have 1..={MAX_CONTEXT_NAME_BYTES} bytes without control characters"
        )));
    }
    Ok(())
}

pub(crate) fn segment(key: &mut Vec<u8>, value: &[u8]) {
    key.extend_from_slice(&(value.len() as u32).to_be_bytes());
    key.extend_from_slice(value);
}

pub(crate) fn owner_key(owner: &str) -> Vec<u8> {
    let mut key = Vec::new();
    segment(&mut key, owner.as_bytes());
    key
}

pub(crate) fn meta_key(tag: u8, rest: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + rest.len());
    key.push(tag);
    key.extend_from_slice(rest);
    key
}

pub(crate) fn name_key(tag: u8, owner: &str, scope: &Scope, name: &str) -> ContextResult<Vec<u8>> {
    let mut key = meta_key(tag, &owner_key(owner));
    segment(&mut key, &encode(scope)?);
    segment(&mut key, name.as_bytes());
    Ok(key)
}

pub(crate) fn session_key(owner: &str, session: &str) -> Vec<u8> {
    let mut key = owner_key(owner);
    segment(&mut key, session.as_bytes());
    key
}

pub(crate) fn identity_key(tag: u8, owner: &str, session: &str, identity: &str) -> Vec<u8> {
    let mut key = meta_key(tag, &session_key(owner, session));
    segment(&mut key, identity.as_bytes());
    key
}

pub(crate) fn operation_key(owner: &str, operation: OperationId) -> Vec<u8> {
    let mut key = meta_key(TAG_OPERATION, &owner_key(owner));
    key.extend_from_slice(&operation.0 .0.to_be_bytes());
    key
}

pub(crate) fn kind_byte(kind: RecordKind) -> u8 {
    match kind {
        RecordKind::Type => 0,
        RecordKind::Object => 1,
        RecordKind::Relation => 2,
        RecordKind::History => 3,
        RecordKind::Checkpoint => 4,
        RecordKind::Action => 5,
        RecordKind::Memory => 6,
    }
}

pub(crate) fn record_key(record: &ContextRef) -> Vec<u8> {
    let mut key = owner_key(&record.owner);
    key.push(kind_byte(record.kind));
    key.extend_from_slice(&record.id.0.to_be_bytes());
    key
}

pub(crate) fn table_key(record: &ContextRef) -> RecordKey {
    RecordKey::scoped(&record.owner, kind_byte(record.kind), record.id)
}

pub(crate) fn payload_key(pin: &RecordPin, chunk: u64) -> Vec<u8> {
    let mut key = table_key(&pin.record).revision(pin.revision);
    key.extend_from_slice(&chunk.to_be_bytes());
    key
}

pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> ContextResult<T> {
    serde_json::from_slice(bytes)
        .map_err(|_| ContextError::Corrupt("invalid persisted record".into()))
}

pub(crate) fn encode<T: Serialize>(value: &T) -> ContextResult<Vec<u8>> {
    Ok(serde_json::to_vec(value)?)
}

pub(crate) fn parse_kind_cursor(
    era: EraId,
    owner: &str,
    kind: RecordKind,
    prefix_len: usize,
    key: &[u8],
    label: &str,
) -> ContextResult<ContextRef> {
    if key.len() != prefix_len + 16 {
        return Err(ContextError::Corrupt(format!("invalid {label} index")));
    }
    let id = u128::from_be_bytes(
        key[prefix_len..]
            .try_into()
            .map_err(|_| ContextError::Corrupt(format!("invalid {label} identity")))?,
    );
    Ok(ContextRef {
        era,
        owner: owner.to_string(),
        kind,
        id: ulid::Ulid(id),
    })
}

pub(crate) fn paginate_prefix<K, T>(
    partition: &PartitionHandle,
    prefix: &[u8],
    start: Vec<u8>,
    skip_start: bool,
    limit: usize,
    limit_msg: &str,
    mut parse_cursor: impl FnMut(&[u8], &[u8]) -> ContextResult<K>,
    mut visit: impl FnMut(&K, &[u8]) -> ContextResult<Option<T>>,
) -> ContextResult<(Vec<T>, Option<K>)> {
    if limit == 0 || limit > 100 {
        return Err(ContextError::InvalidInput(limit_msg.into()));
    }
    let mut items = Vec::new();
    let mut next = None;
    for (scanned, entry) in partition.range(start.clone()..).enumerate() {
        let (key, value) = entry?;
        if !key.starts_with(prefix) {
            break;
        }
        if skip_start && key.as_ref() == start.as_slice() {
            continue;
        }
        if items.len() == limit || scanned == 4096 {
            return Ok((items, next));
        }
        let cursor = parse_cursor(&key, &value)?;
        if let Some(item) = visit(&cursor, &value)? {
            items.push(item);
        }
        next = Some(cursor);
    }
    Ok((items, None))
}

impl ContextStore<'_> {
    pub(crate) fn get_meta<T: DeserializeOwned>(&self, key: &[u8]) -> ContextResult<Option<T>> {
        self.parts.meta.get(key)?.map(|b| decode(&b)).transpose()
    }

    pub(crate) fn check_scope(&self, scope: &Scope) -> ContextResult<()> {
        if !self.access.scopes.contains(scope) {
            return Err(ContextError::AccessDenied);
        }
        Ok(())
    }

    pub(crate) fn check_ref(&self, record: &ContextRef) -> ContextResult<()> {
        if record.owner != self.access.owner || record.era != self.db.era_id {
            return Err(ContextError::AccessDenied);
        }
        Ok(())
    }

    pub(crate) fn fresh_pin(&self, kind: RecordKind) -> RecordPin {
        RecordPin {
            record: ContextRef {
                era: self.db.era_id,
                owner: self.access.owner.clone(),
                kind,
                id: Ulid::new(),
            },
            revision: 1,
        }
    }

    pub(crate) fn provenance(&self) -> Provenance {
        Provenance {
            actor: self.access.actor,
            agent: self.access.agent.clone(),
            session: self.access.session.clone(),
            run: self.access.run.clone(),
            parent_run: self.access.parent_run.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_header(
        &self,
        pin: RecordPin,
        scope: Scope,
        type_pin: Option<RecordPin>,
        sources: Vec<RecordPin>,
        information: InformationKind,
        temporal: TemporalFacts,
        bytes: u64,
        digest: [u8; 32],
        endpoints: Option<Endpoints>,
        history: Option<HistoryEntry>,
        checkpoint: Option<CheckpointMetadata>,
    ) -> RecordHeader {
        RecordHeader {
            pin: pin.clone(),
            scope,
            state: RecordState::Active,
            type_pin,
            sources,
            provenance: self.provenance(),
            information,
            temporal,
            recorded_at_ms: crate::now_ms(),
            payload: PayloadDescriptor {
                revision: pin.revision,
                bytes,
                digest,
            },
            endpoints,
            history,
            checkpoint,
        }
    }

    pub(crate) fn paginate_kind<T>(
        &self,
        kind: RecordKind,
        limit: usize,
        after: Option<&ContextRef>,
        label: &str,
        mut visit: impl FnMut(RecordHeader) -> ContextResult<Option<T>>,
    ) -> ContextResult<(Vec<T>, Option<ContextRef>)> {
        let prefix = RecordKey::scoped_prefix(&self.access.owner, kind_byte(kind));
        let start = if let Some(after) = after {
            self.check_ref(after)?;
            if after.kind != kind {
                return Err(ContextError::InvalidInput(format!(
                    "{label} cursor has the wrong family"
                )));
            }
            table_key(after).into_bytes()
        } else {
            prefix.clone()
        };
        paginate_prefix(
            &self.db.records.heads,
            &prefix,
            start,
            after.is_some(),
            limit,
            &format!("{label} page limit must be 1..=100"),
            |key, _| {
                parse_kind_cursor(
                    self.db.era_id,
                    &self.access.owner,
                    kind,
                    prefix.len(),
                    key,
                    label,
                )
            },
            |reference, _| match self.head_locked(reference) {
                Ok(header) => visit(header),
                Err(ContextError::AccessDenied) => Ok(None),
                Err(e) => Err(e),
            },
        )
    }

    pub(crate) fn head_locked(&self, record: &ContextRef) -> ContextResult<RecordHeader> {
        self.check_ref(record)?;
        let head = self.db.records.head(table_key(record))?
            .ok_or_else(|| ContextError::NotFound(record.clone()))?;
        self.check_scope(&head.scope)?;
        let header = self.header_locked(&RecordPin { record: record.clone(), revision: head.revision })?;
        if header.scope != head.scope || header.state != head.state {
            return Err(ContextError::Corrupt("head and record revision disagree".into()));
        }
        Ok(header)
    }

    pub(crate) fn header_locked(&self, pin: &RecordPin) -> ContextResult<RecordHeader> {
        self.check_ref(&pin.record)?;
        if pin.revision == 0 {
            return Err(ContextError::InvalidInput(
                "revision must be positive".into(),
            ));
        }
        let header: RecordHeader = self.db.records.revision(
            table_key(&pin.record), pin.revision,
        )?.ok_or_else(|| ContextError::NotFound(pin.record.clone()))?;
        if header.pin != *pin {
            return Err(ContextError::Corrupt(
                "record key and identity disagree".into(),
            ));
        }
        self.check_scope(&header.scope)?;
        Ok(header)
    }

    pub fn head(&self, record: &ContextRef) -> ContextResult<RecordHeader> {
        let _guard = self.db.write_lock.lock();
        self.head_locked(record)
    }

    pub fn inspect_header(&self, pin: &RecordPin) -> ContextResult<RecordHeader> {
        let _guard = self.db.write_lock.lock();
        self.header_locked(pin)
    }

    pub(crate) fn available_locked(&self, pin: &RecordPin, active: bool) -> ContextResult<bool> {
        let view = if active {
            EvidenceView::Current { revising: None }
        } else {
            EvidenceView::Historical
        };
        self.available_walk(
            pin,
            view,
            0,
            &mut 0,
            &mut BTreeSet::new(),
            &mut BTreeMap::new(),
        )
    }

    pub(crate) fn available_walk(
        &self,
        pin: &RecordPin,
        view: EvidenceView<'_>,
        depth: usize,
        count: &mut usize,
        path: &mut BTreeSet<RecordPin>,
        memo: &mut BTreeMap<(RecordPin, usize), usize>,
    ) -> ContextResult<bool> {
        let prior = *count;
        *count += 1;
        if depth > 32 || *count > 4096 {
            return Err(ContextError::BudgetExceeded);
        }
        if matches!(view, EvidenceView::Current { revising: Some(r) } if *r == pin.record)
            || !path.insert(pin.clone())
        {
            return Ok(false);
        }
        // Only cache successful, acyclic walks at the same remaining depth.
        // Charge their original cost so reuse cannot widen the traversal budget.
        if let Some(cost) = memo.get(&(pin.clone(), depth)) {
            *count = prior + cost;
            path.remove(pin);
            return if *count > 4096 {
                Err(ContextError::BudgetExceeded)
            } else {
                Ok(true)
            };
        }
        let header = match self.header_locked(pin) {
            Ok(header) => header,
            Err(ContextError::NotFound(_) | ContextError::AccessDenied) => {
                path.remove(pin);
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let head = self.head_locked(&pin.record)?;
        if pin.record.kind == RecordKind::Memory {
            path.remove(pin);
            let current = matches!(view, EvidenceView::Current { .. });
            return self.memory_available_locked(&header, &head, current);
        }
        if let Some(checkpoint) = &header.checkpoint {
            let stale = match view {
                // This transaction advances the epoch that made the checkpoint current.
                EvidenceView::Current { revising: Some(_) } => true,
                EvidenceView::Current { revising: None } => {
                    self.availability_epoch_locked()? != checkpoint.availability_epoch
                }
                EvidenceView::Historical => {
                    checkpoint.availability_epoch < self.checkpoint_redaction_epoch_locked()?
                }
            };
            if stale {
                path.remove(pin);
                return Ok(false);
            }
        }
        if let Some(history) = &header.history {
            if !self.message_available_locked(history)? {
                path.remove(pin);
                return Ok(false);
            }
        }
        // An expired session's records stay available on their own heads,
        // which expiry leaves alone; only purging withdraws them.
        if self.session_purged_locked(&header)? {
            path.remove(pin);
            return Ok(false);
        }
        if head.state == RecordState::Purged
            || header.state == RecordState::Purged
            || (matches!(view, EvidenceView::Current { .. })
                && (head.state != RecordState::Active
                    || head.pin.revision != pin.revision
                    || header.state != RecordState::Active))
        {
            path.remove(pin);
            return Ok(false);
        }
        for source in &header.sources {
            if !self.available_walk(source, view, depth + 1, count, path, memo)? {
                path.remove(pin);
                return Ok(false);
            }
        }
        path.remove(pin);
        if memo.len() < 4096 {
            memo.insert((pin.clone(), depth), *count - prior);
        }
        Ok(true)
    }

    pub(crate) fn validate_sources(
        &self,
        scope: &Scope,
        sources: &[RecordPin],
        information: InformationKind,
        revising: Option<&ContextRef>,
    ) -> ContextResult<()> {
        if information == InformationKind::Instruction
            && !matches!(self.access.actor, Actor::User | Actor::Operator)
        {
            return Err(ContextError::AccessDenied);
        }
        self.check_sources_walk(scope, sources, EvidenceView::Current { revising })
    }

    /// Original snapshots may copy a historical version or a type descriptor.
    /// They retain its exact pin; purge still invalidates every copied payload.
    pub(crate) fn validate_history_sources(
        &self,
        scope: &Scope,
        sources: &[RecordPin],
    ) -> ContextResult<()> {
        self.check_sources_walk(scope, sources, EvidenceView::Historical)
    }

    fn check_sources_walk(
        &self,
        scope: &Scope,
        sources: &[RecordPin],
        view: EvidenceView<'_>,
    ) -> ContextResult<()> {
        self.check_scope(scope)?;
        let is_history = matches!(view, EvidenceView::Historical);
        if sources.len() > MAX_CONTEXT_SOURCES {
            return Err(ContextError::InvalidInput(if is_history {
                "history has too many source references".into()
            } else {
                "context requires 1..=64 source references".into()
            }));
        }
        if !is_history && sources.is_empty() {
            return Err(ContextError::InvalidInput(
                "context requires 1..=64 source references".into(),
            ));
        }
        let mut count = 1;
        let mut path = BTreeSet::new();
        let mut memo = BTreeMap::new();
        for source in sources {
            if source.record.kind == RecordKind::Memory {
                return Err(ContextError::InvalidInput("a memory is never a source".into()));
            }
            if !is_history && source.record.kind == RecordKind::Type {
                return Err(ContextError::InvalidInput(
                    "type definitions are not observation sources".into(),
                ));
            }
            let header = self.header_locked(source)?;
            if header.scope != *scope && header.scope != Scope::Personal {
                return Err(ContextError::AccessDenied);
            }
            if !self.available_walk(source, view, 1, &mut count, &mut path, &mut memo)? {
                if matches!(view, EvidenceView::Current { revising: Some(_) }) {
                    return Err(ContextError::InvalidInput(
                        "revision sources must be available and cannot depend on the revised record"
                            .into(),
                    ));
                }
                return Err(ContextError::Unavailable(source.record.clone()));
            }
        }
        Ok(())
    }

    pub(crate) fn digest<T: Serialize>(&self, domain: &str, input: &T) -> ContextResult<[u8; 32]> {
        let mut h = blake3::Hasher::new_keyed(&self.db.digest_key);
        h.update(crate::DATABASE_FORMAT_ID.as_bytes());
        h.update(&[0]);
        h.update(domain.as_bytes());
        h.update(&encode(&(&self.access.owner, self.provenance(), input))?);
        Ok(*h.finalize().as_bytes())
    }

    pub(crate) fn content_digest(&self, bytes: &[u8]) -> [u8; 32] {
        *blake3::keyed_hash(&self.db.digest_key, bytes).as_bytes()
    }

    pub(crate) fn stored_operation(
        &self,
        operation: OperationId,
    ) -> ContextResult<Option<StoredReceipt>> {
        self.get_meta(&operation_key(&self.access.owner, operation))
    }

    pub fn operation_receipt(&self, operation: OperationId) -> ContextResult<Option<WriteReceipt>> {
        let _guard = self.db.write_lock.lock();
        let stored = self.stored_operation(operation)?;
        if let Some(stored) = &stored {
            self.header_locked(&stored.receipt.pin)?;
        }
        Ok(stored.map(|stored| stored.receipt))
    }

    pub(crate) fn replay(
        &self,
        operation: OperationId,
        digest: [u8; 32],
    ) -> ContextResult<Option<WriteReceipt>> {
        let Some(stored) = self.stored_operation(operation)? else {
            return Ok(None);
        };
        if stored.digest != digest {
            return Err(ContextError::IdempotencyConflict);
        }
        self.header_locked(&stored.receipt.pin)?;
        Ok(Some(stored.receipt))
    }

    pub(crate) fn commit_operation(
        &self,
        mut batch: fjall::Batch,
        operation: OperationId,
        digest: [u8; 32],
        receipt: WriteReceipt,
    ) -> ContextResult<WriteReceipt> {
        batch.insert(
            &self.parts.meta,
            operation_key(&self.access.owner, operation),
            encode(&StoredReceipt {
                digest,
                receipt: receipt.clone(),
            })?,
        );
        batch
            .commit()
            .map_err(|_| ContextError::CommitUnknown(operation))?;
        #[cfg(test)]
        if self
            .parts
            .fail_commit_ack
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ContextError::CommitUnknown(operation));
        }
        Ok(receipt)
    }

    pub(crate) fn put_header(
        &self,
        batch: &mut fjall::Batch,
        header: &RecordHeader,
    ) -> ContextResult<()> {
        let head = Head {
            scope: header.scope.clone(),
            state: header.state,
            revision: header.pin.revision,
        };
        self.db.records.write(
            batch, table_key(&header.pin.record), head.revision, header, Some(&head),
        )?;
        Ok(())
    }

    pub(crate) fn write_chunk(
        &self,
        batch: &mut fjall::Batch,
        pin: &RecordPin,
        chunk: u64,
        bytes: &[u8],
    ) {
        let mut value = Vec::with_capacity(32 + bytes.len());
        value.extend_from_slice(&self.content_digest(bytes));
        value.extend_from_slice(bytes);
        batch.insert(&self.db.records.payloads, payload_key(pin, chunk), value);
    }

    pub(crate) fn put_payload(&self, batch: &mut fjall::Batch, pin: &RecordPin, bytes: &[u8]) {
        for (chunk, bytes) in bytes.chunks(PAYLOAD_CHUNK_BYTES).enumerate() {
            self.write_chunk(batch, pin, chunk as u64, bytes);
        }
    }

    pub(crate) fn payload_slice_locked(
        &self,
        header: &RecordHeader,
        offset: u64,
        limit: usize,
    ) -> ContextResult<PayloadPage> {
        if limit == 0 || limit > MAX_PAYLOAD_PAGE_BYTES || offset > header.payload.bytes {
            return Err(ContextError::InvalidInput(
                "invalid bounded payload range".into(),
            ));
        }
        self.require_content_locked(header)?;
        let end = header
            .payload
            .bytes
            .min(offset.saturating_add(limit as u64));
        let payload_pin = RecordPin {
            record: header.pin.record.clone(),
            revision: header.payload.revision,
        };
        let mut bytes = Vec::with_capacity((end - offset) as usize);
        let mut at = offset;
        while at < end {
            let chunk_index = at / PAYLOAD_CHUNK_BYTES as u64;
            let value = self
                .db.records
                .payloads
                .get(payload_key(&payload_pin, chunk_index))?
                .ok_or_else(|| ContextError::Corrupt("missing committed payload chunk".into()))?;
            if value.len() < 32 || value.len() > PAYLOAD_CHUNK_BYTES + 32 {
                return Err(ContextError::Corrupt("invalid payload chunk length".into()));
            }
            let (digest, chunk) = value.split_at(32);
            if digest != self.content_digest(chunk) {
                return Err(ContextError::Corrupt(
                    "payload chunk checksum mismatch".into(),
                ));
            }
            let chunk_offset = (at % PAYLOAD_CHUNK_BYTES as u64) as usize;
            let count = ((end - at) as usize).min(chunk.len().saturating_sub(chunk_offset));
            if count == 0 {
                return Err(ContextError::Corrupt("short payload chunk".into()));
            }
            bytes.extend_from_slice(&chunk[chunk_offset..chunk_offset + count]);
            at += count as u64;
        }
        Ok(PayloadPage {
            bytes,
            next_offset: (end < header.payload.bytes).then_some(end),
            total_bytes: header.payload.bytes,
        })
    }

    pub fn read_payload(
        &self,
        pin: &RecordPin,
        offset: u64,
        limit: usize,
    ) -> ContextResult<PayloadPage> {
        let _guard = self.db.write_lock.lock();
        let header = self.header_locked(pin)?;
        if !self.available_locked(pin, false)? {
            return Err(ContextError::Unavailable(pin.record.clone()));
        }
        self.payload_slice_locked(&header, offset, limit)
    }

    pub(crate) fn small_payload_locked(&self, header: &RecordHeader) -> ContextResult<Vec<u8>> {
        if header.payload.bytes > MAX_RECORD_BYTES as u64 {
            return Err(ContextError::Corrupt("oversize structured payload".into()));
        }
        let page = self.payload_slice_locked(header, 0, MAX_RECORD_BYTES)?;
        if page.next_offset.is_some() || self.content_digest(&page.bytes) != header.payload.digest {
            return Err(ContextError::Corrupt(
                "structured payload checksum mismatch".into(),
            ));
        }
        Ok(page.bytes)
    }

    pub(crate) fn read_locked(&self, pin: &RecordPin) -> ContextResult<ContextRecord> {
        let header = self.header_locked(pin)?;
        if !self.available_locked(pin, false)? {
            return Err(ContextError::Unavailable(pin.record.clone()));
        }
        let body = if pin.record.kind == RecordKind::History {
            RecordBody::History(
                header
                    .history
                    .clone()
                    .ok_or_else(|| ContextError::Corrupt("history metadata missing".into()))?,
            )
        } else {
            let bytes = self.small_payload_locked(&header)?;
            match pin.record.kind {
                RecordKind::Type => RecordBody::Type(decode(&bytes)?),
                RecordKind::Object => RecordBody::Object(decode(&bytes)?),
                RecordKind::Relation => RecordBody::Relation(decode(&bytes)?),
                RecordKind::Action => RecordBody::Action(decode(&bytes)?),
                RecordKind::Checkpoint => RecordBody::Checkpoint(decode(&bytes)?),
                RecordKind::Memory => RecordBody::Memory(decode(&bytes)?),
                RecordKind::History => unreachable!(),
            }
        };
        let current_state = self.head_locked(&pin.record)?.state;
        Ok(ContextRecord {
            header,
            current_state,
            body,
        })
    }

    pub fn read(&self, pin: &RecordPin) -> ContextResult<ContextRecord> {
        let _guard = self.db.write_lock.lock();
        self.read_locked(pin)
    }

    pub(crate) fn next_revision(
        &self,
        expected: &RecordPin,
    ) -> ContextResult<(RecordHeader, RecordPin)> {
        let head = self.head_locked(&expected.record)?;
        if head.pin.revision != expected.revision {
            return Err(ContextError::RevisionConflict {
                expected: expected.revision,
                actual: head.pin.revision,
            });
        }
        if head.state == RecordState::Purged {
            return Err(ContextError::Unavailable(expected.record.clone()));
        }
        let revision = expected
            .revision
            .checked_add(1)
            .ok_or_else(|| ContextError::Corrupt("revision overflow".into()))?;
        Ok((
            head,
            RecordPin {
                record: expected.record.clone(),
                revision,
            },
        ))
    }
}
