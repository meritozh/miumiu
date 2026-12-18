//! Memories: short texts distilled from history or written by the owner.
//!
//! A memory is a record with revisions. Its sources are history records only,
//! and nothing takes a memory as a source, so revising, retiring or purging a
//! memory never changes what any other record depends on and never advances
//! the availability epoch. Its availability is shallow: its own head, then
//! only its sources' own state and their sessions' state.

use super::storage::*;
use super::*;
use crate::search_index::{Audience, IndexedText, SearchRecord};
use crate::{Actor, OperationId, RecordState, Scope, TemporalFacts};
use std::collections::BTreeSet;

/// How many lexical postings one knowledge match may examine.
const MATCH_POSTINGS: usize = 4096;
const MAX_MATCH_QUERY_BYTES: usize = 4096;
const MAX_MATCH_BYTES: usize = 64 * 1024;

fn class_byte(class: MemoryClass) -> u8 {
    match class {
        MemoryClass::Personal => 0,
        MemoryClass::Knowledge => 1,
    }
}

fn order_prefix(owner: &str, class: MemoryClass) -> Vec<u8> {
    let mut key = meta_key(TAG_MEMORY_ORDER, &owner_key(owner));
    key.push(class_byte(class));
    key
}

/// Active memories of a class, newest revision first.
fn order_key(owner: &str, class: MemoryClass, header: &RecordHeader) -> Vec<u8> {
    let mut key = order_prefix(owner, class);
    key.extend_from_slice(&(u64::MAX - header.recorded_at_ms.max(0) as u64).to_be_bytes());
    key.extend_from_slice(&header.pin.record.id.0.to_be_bytes());
    key
}

fn source_session_prefix(owner: &str, session: &str) -> Vec<u8> {
    meta_key(TAG_MEMORY_SOURCE_SESSION, &session_key(owner, session))
}

fn source_session_key(owner: &str, session: &str, memory: &ContextRef) -> Vec<u8> {
    let mut key = source_session_prefix(owner, session);
    key.extend_from_slice(&memory.id.0.to_be_bytes());
    key
}

/// Checks what a revision says, before anything is read.
fn validate_input(input: &MemoryInput) -> ContextResult<()> {
    let text = &input.body.text;
    if text.trim().is_empty() || text.len() > MAX_MEMORY_TEXT_BYTES {
        return Err(ContextError::InvalidInput(format!(
            "a memory's text must have 1..={MAX_MEMORY_TEXT_BYTES} bytes and not be blank"
        )));
    }
    if input.sources.len() > MAX_MEMORY_SOURCES {
        return Err(ContextError::InvalidInput(format!(
            "a memory revision takes at most {MAX_MEMORY_SOURCES} sources"
        )));
    }
    let distinct: BTreeSet<_> = input.sources.iter().collect();
    if distinct.len() != input.sources.len() {
        return Err(ContextError::InvalidInput("a memory source is listed twice".into()));
    }
    Ok(())
}

impl ContextStore<'_> {
    /// Writes a new memory. Its sources must be available history records; a
    /// distilled personal memory takes only user messages.
    pub fn save_memory(&self, operation: OperationId, input: MemoryInput) -> ContextResult<WriteReceipt> {
        self.write_memory(operation, None, input)
    }

    /// Writes a new revision of an active memory; its class cannot change.
    /// `expected_revision`, when given, must be the memory's current revision.
    pub fn revise_memory(
        &self,
        operation: OperationId,
        memory: &ContextRef,
        expected_revision: Option<u64>,
        input: MemoryInput,
    ) -> ContextResult<WriteReceipt> {
        self.write_memory(operation, Some((memory, expected_revision)), input)
    }

    /// Forgets an active memory: it is no longer listed or matched, while its
    /// revisions stay readable by pin.
    pub fn retire_memory(
        &self,
        operation: OperationId,
        memory: &ContextRef,
        expected_revision: Option<u64>,
    ) -> ContextResult<WriteReceipt> {
        self.check_memory_authority(memory)?;
        let _guard = self.db.write_lock.lock();
        let digest = self.digest("retire-memory", &(memory, expected_revision))?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        let previous = self.active_memory_locked(memory, expected_revision)?;
        let body = self.memory_body_locked(&previous)?;
        let mut batch = self.db.durable_batch();
        let pin = self.memory_tombstone(&mut batch, &previous, Some(body.class), RecordState::Retired)?;
        self.commit_operation(batch, operation, digest, WriteReceipt { pin, history_sequence: None })
    }

    /// Erases a memory: every revision becomes unavailable and its texts are deleted.
    pub fn purge_memory(&self, operation: OperationId, memory: &ContextRef) -> ContextResult<WriteReceipt> {
        self.check_memory_authority(memory)?;
        let _guard = self.db.write_lock.lock();
        let digest = self.digest("purge-memory", memory)?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        let previous = self.head_locked(memory)?;
        if previous.state == RecordState::Purged {
            return Err(ContextError::Unavailable(memory.clone()));
        }
        let mut batch = self.db.durable_batch();
        let pin = self.purge_memory_locked(&mut batch, &previous)?;
        self.commit_operation(batch, operation, digest, WriteReceipt { pin, history_sequence: None })
    }

    /// One memory as it stands, with what has become of each source. A purged
    /// memory, or one with a purged source, is unavailable.
    pub fn memory(&self, memory: &ContextRef) -> ContextResult<MemoryRecord> {
        if memory.kind != RecordKind::Memory {
            return Err(ContextError::InvalidInput("expected a memory reference".into()));
        }
        let _guard = self.db.write_lock.lock();
        let head = self.head_locked(memory)?;
        self.memory_record_locked(head)?
            .ok_or_else(|| ContextError::Unavailable(memory.clone()))
    }

    /// Active memories of a class, newest revision first.
    pub fn list_memories(
        &self,
        class: MemoryClass,
        after: Option<&MemoryCursor>,
        limit: usize,
    ) -> ContextResult<MemoryPage> {
        self.check_scope(&Scope::Personal)?;
        let _guard = self.db.write_lock.lock();
        let prefix = order_prefix(&self.access.owner, class);
        self.memory_page(&prefix, after, limit, |value| {
            let pin: RecordPin = decode(value)?;
            let head = self.head_locked(&pin.record)?;
            if head.pin != pin || head.state != RecordState::Active {
                return Err(ContextError::Corrupt("memory order index is stale".into()));
            }
            self.memory_record_locked(head)
        })
    }

    /// Memories any revision of which took a source from `session`, except
    /// purged ones: what purging that session would erase.
    pub fn memories_from_session(
        &self,
        session: &str,
        after: Option<&MemoryCursor>,
        limit: usize,
    ) -> ContextResult<MemoryPage> {
        validate_name(session, "session")?;
        self.check_scope(&Scope::Personal)?;
        let _guard = self.db.write_lock.lock();
        let prefix = source_session_prefix(&self.access.owner, session);
        self.memory_page(&prefix, after, limit, |value| {
            let memory: ContextRef = decode(value)?;
            self.memory_record_locked(self.head_locked(&memory)?)
        })
    }

    /// Active knowledge memories that share terms with `text`, best match
    /// first (an exact phrase, then more terms, then newer), whose texts fit
    /// together in `max_bytes`.
    pub fn match_knowledge(&self, text: &str, max_bytes: usize) -> ContextResult<Vec<MemoryRecord>> {
        if text.trim().is_empty() || text.len() > MAX_MATCH_QUERY_BYTES || max_bytes == 0 || max_bytes > MAX_MATCH_BYTES {
            return Err(ContextError::InvalidInput("invalid bounded knowledge match".into()));
        }
        self.check_scope(&Scope::Personal)?;
        let _guard = self.db.write_lock.lock();
        let matches = self.db.search.find(
            text,
            &[Audience::Owner(self.access.owner.clone())],
            &[Scope::Personal],
            MATCH_POSTINGS,
        )?;
        let mut ranked = Vec::new();
        for (record, matched) in matches.records {
            // Old knowledge objects share the owner's lexical stream.
            let SearchRecord::Scoped(pin) = record else { continue };
            if pin.record.kind != RecordKind::Memory {
                continue;
            }
            let head = self.head_locked(&pin.record)?;
            if head.pin != pin || head.state != RecordState::Active {
                continue;
            }
            if let Some(memory) = self.memory_record_locked(head)? {
                ranked.push(((matched.exact, matched.terms, memory.recorded_at_ms), memory));
            }
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0));
        let mut used = 0;
        let mut fitting = Vec::new();
        for (_, memory) in ranked {
            if used + memory.body.text.len() <= max_bytes {
                used += memory.body.text.len();
                fitting.push(memory);
            }
        }
        Ok(fitting)
    }

    /// Purges, inside a session's tombstone batch, every memory any revision
    /// of which took a source from that session.
    pub(crate) fn purge_session_memories(&self, batch: &mut fjall::Batch, session: &str) -> ContextResult<()> {
        for entry in self.parts.meta.prefix(source_session_prefix(&self.access.owner, session)) {
            let memory: ContextRef = decode(&entry?.1)?;
            let head = self.head_locked(&memory)?;
            if head.state != RecordState::Purged {
                self.purge_memory_locked(batch, &head)?;
            }
        }
        Ok(())
    }

    /// A memory's shallow availability: its head, then only its sources' own
    /// state and their sessions' state, never their sources.
    pub(crate) fn memory_available_locked(
        &self,
        header: &RecordHeader,
        head: &RecordHeader,
        current: bool,
    ) -> ContextResult<bool> {
        if head.state == RecordState::Purged
            || (current && (head.state != RecordState::Active || head.pin != header.pin))
        {
            return Ok(false);
        }
        for source in &header.sources {
            if self.source_state_locked(source)? == SourceState::Purged {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn write_memory(
        &self,
        operation: OperationId,
        revising: Option<(&ContextRef, Option<u64>)>,
        input: MemoryInput,
    ) -> ContextResult<WriteReceipt> {
        if let Some((memory, _)) = revising {
            self.check_memory_authority(memory)?;
        } else {
            self.check_writer()?;
        }
        validate_input(&input)?;
        let _guard = self.db.write_lock.lock();
        let digest = self.digest("write-memory", &(&revising, &input))?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        let previous = revising
            .map(|(memory, expected)| self.active_memory_locked(memory, expected))
            .transpose()?;
        if let Some(previous) = &previous {
            if self.memory_body_locked(previous)?.class != input.body.class {
                return Err(ContextError::InvalidInput("a memory's class cannot change".into()));
            }
        }
        let sessions = self.validate_memory_sources(&input)?;
        let pin = match &previous {
            Some(previous) => self.next_revision(&previous.pin)?.1,
            None => self.fresh_pin(RecordKind::Memory),
        };
        let bytes = encode(&input.body)?;
        let information = match input.body.origin {
            MemoryOrigin::Distilled => InformationKind::Inference,
            MemoryOrigin::Owner => InformationKind::Observation,
        };
        let header = self.build_header(
            pin.clone(),
            Scope::Personal,
            None,
            input.sources,
            information,
            TemporalFacts::observed_at(crate::now_ms()),
            bytes.len() as u64,
            self.content_digest(&bytes),
            None,
            None,
            None,
        );
        let owner = &self.access.owner;
        let class = input.body.class;
        let mut batch = self.db.durable_batch();
        self.put_payload(&mut batch, &pin, &bytes);
        self.put_header(&mut batch, &header)?;
        if let Some(previous) = &previous {
            batch.remove(&self.parts.meta, order_key(owner, class, previous));
        }
        batch.insert(&self.parts.meta, order_key(owner, class, &header), encode(&pin)?);
        if class == MemoryClass::Knowledge {
            self.db.search.replace(
                &mut batch,
                table_key(&pin.record),
                Some(IndexedText {
                    record: SearchRecord::Scoped(pin.clone()),
                    scope: &Scope::Personal,
                    text: &input.body.text,
                }),
            )?;
        }
        // Every revision registers its sessions, so purging any of them finds the memory.
        for session in sessions {
            batch.insert(
                &self.parts.meta,
                source_session_key(owner, &session, &pin.record),
                encode(&pin.record)?,
            );
        }
        self.commit_operation(batch, operation, digest, WriteReceipt { pin, history_sequence: None })
    }

    /// Checks each source and returns the sessions they belong to.
    fn validate_memory_sources(&self, input: &MemoryInput) -> ContextResult<BTreeSet<String>> {
        let user_only = input.body.class == MemoryClass::Personal && input.body.origin == MemoryOrigin::Distilled;
        let mut sessions = BTreeSet::new();
        for source in &input.sources {
            if source.record.kind != RecordKind::History {
                return Err(ContextError::InvalidInput("a memory's sources are history records".into()));
            }
            let header = self.header_locked(source)?;
            if header.scope != Scope::Personal {
                return Err(ContextError::AccessDenied);
            }
            let history = header
                .history
                .as_ref()
                .ok_or_else(|| ContextError::Corrupt("history metadata missing".into()))?;
            if user_only && history.kind != HistoryKind::UserMessage {
                return Err(ContextError::InvalidInput(
                    "a distilled personal memory comes only from user messages".into(),
                ));
            }
            if self.source_state_locked(source)? == SourceState::Purged {
                return Err(ContextError::Unavailable(source.record.clone()));
            }
            sessions.insert(history.session.clone());
        }
        Ok(sessions)
    }

    /// What has become of a history record a memory came from.
    fn source_state_locked(&self, source: &RecordPin) -> ContextResult<SourceState> {
        let header = self.header_locked(source)?;
        let head = self.head_locked(&source.record)?;
        if head.state == RecordState::Purged || header.state == RecordState::Purged {
            return Ok(SourceState::Purged);
        }
        let session = header
            .history
            .as_ref()
            .ok_or_else(|| ContextError::Corrupt("history metadata missing".into()))?
            .session
            .as_str();
        Ok(match self.session_state_locked(session)? {
            SessionState::Active => SourceState::Available,
            SessionState::Expired { .. } => SourceState::Expired,
            SessionState::Purged { .. } => SourceState::Purged,
        })
    }

    /// The head of an active memory, checked against an expected revision.
    fn active_memory_locked(&self, memory: &ContextRef, expected: Option<u64>) -> ContextResult<RecordHeader> {
        let head = self.head_locked(memory)?;
        if let Some(expected) = expected.filter(|expected| *expected != head.pin.revision) {
            return Err(ContextError::RevisionConflict { expected, actual: head.pin.revision });
        }
        match head.state {
            RecordState::Active => Ok(head),
            RecordState::Purged => Err(ContextError::Unavailable(memory.clone())),
            _ => Err(ContextError::InvalidInput("only an active memory changes".into())),
        }
    }

    fn memory_body_locked(&self, header: &RecordHeader) -> ContextResult<MemoryBody> {
        decode(&self.small_payload_locked(header)?)
    }

    /// The memory a head stands for, or `None` when it is unavailable.
    fn memory_record_locked(&self, head: RecordHeader) -> ContextResult<Option<MemoryRecord>> {
        if head.state == RecordState::Purged {
            return Ok(None);
        }
        let mut sources = Vec::with_capacity(head.sources.len());
        for pin in &head.sources {
            let state = self.source_state_locked(pin)?;
            if state == SourceState::Purged {
                return Ok(None);
            }
            let history = self
                .header_locked(pin)?
                .history
                .ok_or_else(|| ContextError::Corrupt("history metadata missing".into()))?;
            sources.push(MemorySource {
                pin: pin.clone(),
                session: history.session,
                sequence: history.sequence,
                state,
            });
        }
        Ok(Some(MemoryRecord {
            body: self.memory_body_locked(&head)?,
            pin: head.pin,
            state: head.state,
            recorded_at_ms: head.recorded_at_ms,
            sources,
        }))
    }

    fn memory_page(
        &self,
        prefix: &[u8],
        after: Option<&MemoryCursor>,
        limit: usize,
        mut load: impl FnMut(&[u8]) -> ContextResult<Option<MemoryRecord>>,
    ) -> ContextResult<MemoryPage> {
        let start = match after {
            Some(cursor) if !cursor.key.starts_with(prefix) => {
                return Err(ContextError::InvalidInput("memory cursor belongs to another listing".into()))
            }
            Some(cursor) => cursor.key.clone(),
            None => prefix.to_vec(),
        };
        let (memories, next) = paginate_prefix(
            &self.parts.meta,
            prefix,
            start,
            after.is_some(),
            limit,
            "memory page limit must be 1..=100",
            |key, _| Ok(MemoryCursor { key: key.to_vec() }),
            |_, value| load(value),
        )?;
        Ok(MemoryPage { memories, next })
    }

    /// Marks a memory purged in a new revision and erases what it said.
    fn purge_memory_locked(&self, batch: &mut fjall::Batch, head: &RecordHeader) -> ContextResult<RecordPin> {
        let class = match head.state {
            RecordState::Active => Some(self.memory_body_locked(head)?.class),
            _ => None,
        };
        let pin = self.memory_tombstone(batch, head, class, RecordState::Purged)?;
        self.delete_payloads(batch, &pin.record)?;
        Ok(pin)
    }

    /// Writes a memory's next revision in `state`, taking it out of the
    /// listing and the lexical index. `class` is given while it is still listed.
    fn memory_tombstone(
        &self,
        batch: &mut fjall::Batch,
        head: &RecordHeader,
        class: Option<MemoryClass>,
        state: RecordState,
    ) -> ContextResult<RecordPin> {
        let (_, pin) = self.next_revision(&head.pin)?;
        let mut header = head.clone();
        header.pin = pin.clone();
        header.state = state;
        header.provenance = self.provenance();
        header.recorded_at_ms = crate::now_ms();
        self.put_header(batch, &header)?;
        if let Some(class) = class {
            batch.remove(&self.parts.meta, order_key(&self.access.owner, class, head));
        }
        self.db.search.replace(batch, table_key(&pin.record), None)?;
        Ok(pin)
    }

    /// Memories are written by the harness and the owner, never by a model.
    fn check_writer(&self) -> ContextResult<()> {
        if self.access.actor == Actor::Assistant {
            return Err(ContextError::AccessDenied);
        }
        self.check_scope(&Scope::Personal)
    }

    fn check_memory_authority(&self, memory: &ContextRef) -> ContextResult<()> {
        if memory.kind != RecordKind::Memory {
            return Err(ContextError::InvalidInput("expected a memory reference".into()));
        }
        self.check_writer()
    }
}
