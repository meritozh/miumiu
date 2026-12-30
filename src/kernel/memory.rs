//! Memory operations share the same physical writer as the session log.
//! Only host code can submit a validated distillation round. No model or
//! tool receives the store, an unbounded query, or the writer handle.
mod model;
pub use model::ModelMemory;

use super::{Error, Kernel, Result, SessionId};
use miumiu_core::alignment::{
    AlignmentProvider, CardChange, CardFact, CardScope, FactClass, MemoryDelta, MemoryEvent, Scope,
};
use mmdb::store::memory::{Applied, Mutation, OwnerEdit};
use uuid::Uuid;

pub use mmdb::store::memory::{
    Distillation, DistilledChange, EventBatch, Memory, MemoryCursor, MemoryPage, MergeBasis,
    ProposalResult, Source, MAX_MEMORY_SOURCES, MAX_MEMORY_TEXT_BYTES, MAX_MERGED_MEMORIES,
};

#[derive(Debug)]
pub enum SourceContent {
    Available(miumiu_core::entry::Record),
    Expired { at_ms: u64 },
}

#[derive(Debug)]
pub struct MemoryDetail {
    pub memory: Memory,
    pub sources: Vec<SourceContent>,
    pub merged: Vec<(Memory, bool)>,
}

fn cited_entries(db: &mmdb::ReadView, memory: &Memory) -> Result<Vec<SourceContent>> {
    let mut sources = Vec::with_capacity(memory.sources.len());
    for source in &memory.sources {
        if let Some(at_ms) = db.expired_at(source.session)? {
            sources.push(SourceContent::Expired { at_ms });
            continue;
        }
        let (head, _) = db.session_tip(source.session)?.ok_or(Error::NotFound)?;
        if source.seq < head.spec.visible_from {
            return Err(Error::NotFound);
        }
        let record = db
            .records(source.session, source.seq.saturating_sub(1))
            .next()
            .transpose()?
            .filter(|r| r.seq == source.seq)
            .ok_or(mmdb::StoreError::Corrupt("missing cited memory source"))?;
        sources.push(SourceContent::Available(record));
    }
    Ok(sources)
}

impl Kernel {
    /// Read the fact, cited entries and merge basis from one snapshot.
    /// Expiry strips originals. A purge removes the whole fact.
    pub async fn memory_detail(&self, id: Uuid) -> Result<MemoryDetail> {
        self.reader
            .read(move |db| {
                let memory = db.memory(id)?.ok_or(Error::NotFound)?;
                let sources = cited_entries(db, &memory)?;
                let merged = db.merge_basis(&memory)?;
                Ok(MemoryDetail {
                    memory,
                    sources,
                    merged,
                })
            })
            .await
    }

    pub async fn memories(
        &self,
        class: Option<FactClass>,
        after: Option<MemoryCursor>,
        limit: usize,
    ) -> Result<MemoryPage> {
        self.memory_page(class, false, after, limit).await
    }

    pub async fn memory_page(
        &self,
        class: Option<FactClass>,
        review: bool,
        after: Option<MemoryCursor>,
        limit: usize,
    ) -> Result<MemoryPage> {
        self.reader
            .read(move |db| {
                db.memory_page(class, review, after, limit)
                    .map_err(Error::request)
            })
            .await
    }

    /// Return whole commits in cursor order. Resume after the last batch.
    pub async fn events_after(&self, after: u64) -> Result<Vec<EventBatch>> {
        self.reader
            .read(move |db| {
                Ok(db
                    .events_after(mmdb::CommitCursor(after))
                    .take(100)
                    .collect::<Result<_, _>>()?)
            })
            .await
    }

    /// Only active Owner-tier statements in this session's scope can reach
    /// a provider. Freeze the basis in the same snapshot as the projection.
    pub async fn card_facts(&self, scope: CardScope) -> Result<(Vec<CardFact>, u64)> {
        self.reader.read(move |db| card_facts(db, &scope)).await
    }

    pub async fn memory(&self, id: Uuid) -> Result<Memory> {
        self.reader
            .read(move |db| db.memory(id)?.ok_or(Error::NotFound))
            .await
    }

    pub async fn match_knowledge(&self, text: String, max_bytes: usize) -> Result<Vec<Memory>> {
        self.reader
            .read(move |db| db.match_knowledge(&text, max_bytes).map_err(Error::request))
            .await
    }

    pub async fn remember(
        &self,
        operation: Uuid,
        class: FactClass,
        scope: Scope,
        text: String,
    ) -> Result<Memory> {
        self.owner_edit(operation, OwnerEdit::Add { class, scope, text })
            .await
    }

    pub async fn revise(
        &self,
        operation: Uuid,
        id: Uuid,
        expected: Option<u64>,
        text: String,
    ) -> Result<Memory> {
        self.owner_edit(operation, OwnerEdit::Revise { id, expected, text })
            .await
    }

    pub async fn confirm(
        &self,
        operation: Uuid,
        id: Uuid,
        expected: u64,
        text: Option<String>,
    ) -> Result<Memory> {
        self.owner_edit(operation, OwnerEdit::Confirm { id, expected, text })
            .await
    }

    pub async fn forget(&self, operation: Uuid, id: Uuid, expected: Option<u64>) -> Result<Memory> {
        self.owner_edit(operation, OwnerEdit::Forget { id, expected })
            .await
    }

    pub async fn undo_merge(&self, operation: Uuid, id: Uuid, expected: u64) -> Result<Memory> {
        self.owner_edit(operation, OwnerEdit::Unmerge { id, expected })
            .await
    }

    async fn owner_edit(&self, operation: Uuid, edit: OwnerEdit) -> Result<Memory> {
        match self
            .writer
            .memory(
                Mutation::Owner { operation, edit },
                self.drivers.clock.now_ms(),
            )
            .await?
        {
            Applied::Item(item) => Ok(item),
            Applied::Count(_) | Applied::Proposals(_) => {
                Err(mmdb::StoreError::Corrupt("missing owner receipt").into())
            }
        }
    }

    /// Clear just the active distilled set, preserving Owner revisions.
    pub async fn clear_memory(&self) -> Result<usize> {
        match self
            .writer
            .memory(Mutation::ClearDistilled, self.drivers.clock.now_ms())
            .await?
        {
            Applied::Count(count) => Ok(count),
            Applied::Item(_) | Applied::Proposals(_) => {
                Err(mmdb::StoreError::Corrupt("missing clear count").into())
            }
        }
    }

    pub async fn distilled_through(&self, id: SessionId) -> Result<u64> {
        self.reader
            .read(move |db| {
                db.head_record(id)?.ok_or(Error::NotFound)?;
                Ok(db.distilled_through(id)?)
            })
            .await
    }

    /// A stale watermark or revision rejects the entire batch. Reread the
    /// committed position before retrying, including after a lost ack.
    pub async fn distill(&self, round: Distillation) -> Result<ProposalResult> {
        match self
            .writer
            .memory(Mutation::Distill(round), self.drivers.clock.now_ms())
            .await?
        {
            Applied::Proposals(result) => Ok(result),
            Applied::Item(_) | Applied::Count(_) => {
                Err(mmdb::StoreError::Corrupt("missing distillation result").into())
            }
        }
    }
}

pub(super) fn card_facts(db: &mmdb::ReadView, scope: &CardScope) -> Result<(Vec<CardFact>, u64)> {
    let mut facts = Vec::new();
    let mut after = None;
    loop {
        let page = db.memories(None, after, 100)?;
        facts.extend(
            page.memories
                .into_iter()
                .filter_map(|item| card_fact(item, scope)),
        );
        let Some(next) = page.next else { break };
        after = Some(next);
    }
    facts.sort_unstable_by_key(|f| (f.class, f.id));
    Ok((facts, db.change_hints()?.memory.0))
}

fn card_fact(item: Memory, scope: &CardScope) -> Option<CardFact> {
    let tier = item.tier.owner()?;
    if item.forgotten || !scope.includes(item.class, &item.scope) {
        return None;
    }
    Some(CardFact {
        id: item.id,
        class: item.class,
        tier,
        scope: item.scope,
        statement: item.text,
        since_ms: item.revised_at_ms,
    })
}

/// Coalesce edits to the last event per identity. Read the corresponding
/// row from this same snapshot, never an earlier statement from the log.
pub(super) fn delta(
    db: &mmdb::ReadView,
    scope: &CardScope,
    after: u64,
    provider: &dyn AlignmentProvider,
) -> Result<Option<String>> {
    let mut latest = std::collections::BTreeMap::new();
    let mut through = after;
    for batch in db.events_after(mmdb::CommitCursor(after)) {
        let batch = batch?;
        through = batch.cursor.0;
        for (position, event) in batch.events.into_iter().enumerate() {
            latest.insert(event.fact(), (through, position, event));
        }
    }
    let mut ordered: Vec<_> = latest.into_values().collect();
    // Withdraw the old statements before presenting their replacements,
    // preserving member order within the transaction.
    ordered.sort_by_key(|(cursor, position, event)| {
        (
            *cursor,
            !matches!(event, MemoryEvent::Invalidated { .. }),
            *position,
        )
    });
    let mut changes = Vec::new();
    for (_, _, event) in ordered {
        match event {
            MemoryEvent::Invalidated {
                fact,
                class,
                tier,
                scope: origin,
                ..
            } => {
                if tier.owner().is_some() && scope.includes(class, &origin) {
                    changes.push(CardChange::Withdrawn(fact));
                }
            }
            MemoryEvent::Asserted { fact, .. }
            | MemoryEvent::Confirmed { fact }
            | MemoryEvent::Revised { fact, .. }
            | MemoryEvent::Restored { fact, .. } => {
                let item = db
                    .memory(fact)?
                    .ok_or(mmdb::StoreError::Corrupt("missing active fact"))?;
                if let Some(fact) = card_fact(item, scope) {
                    changes.push(CardChange::Upsert(fact));
                }
            }
        }
    }
    Ok((!changes.is_empty()).then(|| MemoryDelta::encode(through, provider.delta(&changes))))
}
