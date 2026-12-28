//! Memory operations share the same physical writer as the session log.
//! Only host code can submit a validated distillation round. No model or
//! tool receives the store, an unbounded query, or the writer handle.
use super::{Error, Kernel, Result, SessionId};
use miumiu_core::alignment::{CardFact, CardScope, FactClass, Scope};
use mmdb::store::memory::{Applied, Mutation, OwnerEdit};
use uuid::Uuid;

pub use mmdb::store::memory::{
    Distillation, DistilledChange, EventBatch, Memory, MemoryCursor, MemoryPage, ProposalResult,
    Source, MAX_MEMORY_SOURCES, MAX_MEMORY_TEXT_BYTES,
};

#[derive(Debug)]
pub enum SourceContent {
    Available(miumiu_core::entry::Record),
    Expired { at_ms: u64 },
}

impl Kernel {
    /// Fetch only the cited entries in this revision and one snapshot.
    /// Expiry strips originals. A purge removes the whole fact.
    pub async fn memory_detail(&self, id: Uuid) -> Result<(Memory, Vec<SourceContent>)> {
        self.reader
            .read(move |db| {
                let memory = db.memory(id)?.ok_or(Error::NotFound)?;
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
                Ok((memory, sources))
            })
            .await
    }

    pub async fn memories(
        &self,
        class: Option<FactClass>,
        after: Option<MemoryCursor>,
        limit: usize,
    ) -> Result<MemoryPage> {
        self.reader
            .read(move |db| db.memories(class, after, limit).map_err(Error::request))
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
        self.reader
            .read(move |db| {
                let mut facts = Vec::new();
                let mut after = None;
                loop {
                    let page = db.memories(None, after, 100)?;
                    facts.extend(page.memories.into_iter().filter_map(|item| {
                        let tier = item.tier.owner()?;
                        scope.includes(item.class, &item.scope).then_some(CardFact {
                            id: item.id,
                            class: item.class,
                            tier,
                            scope: item.scope,
                            statement: item.text,
                            since_ms: item.revised_at_ms,
                        })
                    }));
                    let Some(next) = page.next else { break };
                    after = Some(next);
                }
                facts.sort_unstable_by_key(|f| (f.class, f.id));
                Ok((facts, db.change_hints()?.memory.0))
            })
            .await
    }

    /// One snapshot, with distilled and forgotten items excluded before
    /// taking a bounded set of recent Owner statements. An arbitrary number
    /// of newer inferences must not crowd the Owner out of this view.
    pub async fn owner_statements(&self) -> Result<std::collections::BTreeMap<Uuid, String>> {
        self.reader
            .read(|db| {
                let mut after = None;
                let mut statements = std::collections::BTreeMap::new();
                loop {
                    let page = db.memories(Some(FactClass::Personal), after, 100)?;
                    let remaining = 100 - statements.len();
                    statements.extend(
                        page.memories
                            .into_iter()
                            .filter(|item| {
                                item.tier.owner().is_some() && item.scope == Scope::Global
                            })
                            .take(remaining)
                            .map(|item| (item.id, item.text)),
                    );
                    if statements.len() == 100 || page.next.is_none() {
                        return Ok(statements);
                    }
                    after = page.next;
                }
            })
            .await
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
