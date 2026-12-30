//! One current fact per memory. Keep provenance across revisions even when
//! an Owner rewrite clears the current citations. A session purge must still
//! withdraw every fact that ever depended on it.
mod index;
mod merge;
use super::*;
use miumiu_core::{
    alignment::{
        assign_tier, normalize_statement, FactClass, MemoryEvent, Provenance, Scope, Tier, Why,
    },
    decide::{TurnRecord, TurnState},
    entry::{Actor, Answer, Author, Entry, Record, ToolResult},
    session::{Seq, SessionSpec},
};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_MEMORY_TEXT_BYTES: usize = 1024;
pub const MAX_MEMORY_SOURCES: usize = 8;
pub const MAX_MERGED_MEMORIES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeBasis {
    pub id: Uuid,
    pub revision: u64,
}

impl MergeBasis {
    pub fn holds(&self, memory: &Memory) -> bool {
        !memory.forgotten && self.id == memory.id && self.revision == memory.revision
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub session: SessionId,
    pub seq: Seq,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub id: Uuid,
    pub class: FactClass,
    pub revision: u64,
    pub tier: Tier,
    pub scope: Scope,
    pub text: String,
    pub sources: Vec<Source>,
    #[serde(default)]
    pub merges: Vec<MergeBasis>,
    pub forgotten: bool,
    pub revised_at_ms: u64,
}

impl Memory {
    fn invalidation(&self, why: Why) -> MemoryEvent {
        MemoryEvent::Invalidated {
            fact: self.id,
            tier: self.tier,
            class: self.class,
            scope: self.scope.clone(),
            why,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Fact {
    item: Memory,
    cursor: CommitCursor,
    lineage: BTreeSet<SessionId>,
    /// Retained through expiry, when the evidence itself is unavailable.
    tool_evidence: bool,
    /// Only archived members can point at a confirmed replacement.
    #[serde(default)]
    superseded_by: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize)]
pub enum OwnerEdit {
    Add {
        class: FactClass,
        scope: Scope,
        text: String,
    },
    Revise {
        id: Uuid,
        expected: Option<u64>,
        text: String,
    },
    Confirm {
        id: Uuid,
        expected: u64,
        text: Option<String>,
    },
    Unmerge {
        id: Uuid,
        expected: u64,
    },
    Forget {
        id: Uuid,
        expected: Option<u64>,
    },
}

#[derive(Debug, Clone)]
pub enum DistilledChange {
    Merge {
        merges: Vec<MergeBasis>,
        text: String,
        sources: Vec<Seq>,
    },
    Add {
        class: FactClass,
        text: String,
        sources: Vec<Seq>,
    },
    Revise {
        id: Uuid,
        expected: u64,
        text: String,
        sources: Vec<Seq>,
    },
    Forget {
        id: Uuid,
        expected: u64,
    },
}

/// Apply the entire round and advance its high-water mark atomically.
#[derive(Debug, Clone)]
pub struct Distillation {
    pub session: SessionId,
    pub from: Seq,
    pub through: Seq,
    pub changes: Vec<DistilledChange>,
}

#[derive(Debug, Clone)]
pub enum Mutation {
    Owner {
        operation: Uuid,
        edit: OwnerEdit,
    },
    ClearDistilled,
    Distill(Distillation),
    /// A model proposal during the current turn. It cannot name a tier,
    /// an existing fact, a different scope or a distillation watermark.
    Remember {
        source: Source,
        class: FactClass,
        text: String,
    },
}

#[derive(Debug)]
pub enum Applied {
    Item(Memory),
    Count(usize),
    Proposals(ProposalResult),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProposalResult {
    pub changed: Vec<Uuid>,
    pub fenced: usize,
    pub redundant: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MemoryCursor {
    review: bool,
    only: Option<FactClass>,
    class: FactClass,
    cursor: CommitCursor,
    id: Uuid,
}

#[derive(Debug)]
pub struct MemoryPage {
    pub memories: Vec<Memory>,
    pub next: Option<MemoryCursor>,
}

impl Storage {
    fn fence_key(&self, text: &str) -> Vec<u8> {
        let digest = blake3::keyed_hash(
            &self.identity.digest_key,
            normalize_statement(text).as_bytes(),
        );
        [b"fence/".as_slice(), digest.as_bytes()].concat()
    }
}

fn watermark_key(id: SessionId) -> Vec<u8> {
    [b"distilled/".as_slice(), id.0.as_bytes()].concat()
}

fn source_prefix(id: SessionId) -> Vec<u8> {
    [b"source/".as_slice(), id.0.as_bytes()].concat()
}

fn source_key(session: SessionId, id: Uuid) -> Vec<u8> {
    [source_prefix(session).as_slice(), id.as_bytes()].concat()
}

/// A cursor covers the whole transaction. A consumer can resume without
/// splitting a distillation, a clear or an any-source purge across pages.
#[derive(Debug, PartialEq, Eq)]
pub struct EventBatch {
    pub cursor: CommitCursor,
    pub events: Vec<MemoryEvent>,
}

impl Spaces {
    fn append_events(
        &self,
        tx: &mut Tx<'_>,
        cursor: CommitCursor,
        events: &[MemoryEvent],
    ) -> Result<()> {
        if !events.is_empty() {
            tx.insert(
                &self.memory_events,
                cursor.0.to_be_bytes(),
                serde_json::to_vec(events)?,
            );
        }
        Ok(())
    }
}

impl ReadView {
    pub fn events_after(
        &self,
        after: CommitCursor,
    ) -> impl Iterator<Item = Result<EventBatch>> + '_ {
        use std::ops::Bound::{Excluded, Unbounded};
        self.snapshot
            .range(
                &self.storage.spaces.memory_events,
                (Excluded(after.0.to_be_bytes()), Unbounded),
            )
            .map(|row| {
                let (key, bytes) = row.into_inner()?;
                Ok(EventBatch {
                    cursor: CommitCursor(u64::from_be_bytes(fixed(&key)?)),
                    events: decode(&bytes)?,
                })
            })
    }

    pub fn distilled_through(&self, session: SessionId) -> Result<Seq> {
        Ok(get(
            &self.snapshot,
            &self.storage.spaces.meta,
            watermark_key(session),
        )?
        .unwrap_or(0))
    }

    pub fn memory(&self, id: Uuid) -> Result<Option<Memory>> {
        Ok(
            get::<Fact>(&self.snapshot, &self.storage.spaces.facts, id.as_bytes())?
                .map(|fact| fact.item),
        )
    }

    /// Model reads share a single scope and provenance check, including
    /// direct lookups by an ID the caller did not obtain through recall.
    pub fn model_memory(&self, id: Uuid, project: Option<&str>) -> Result<Option<Memory>> {
        let fact: Option<Fact> = get(&self.snapshot, &self.storage.spaces.facts, id.as_bytes())?;
        Ok(fact
            .filter(|f| f.recallable() && f.item.scope.visible_in(project))
            .map(|f| f.item))
    }

    pub fn memories_from_session(
        &self,
        session: SessionId,
    ) -> impl Iterator<Item = Result<Uuid>> + '_ {
        let prefix = source_prefix(session);
        let len = prefix.len();
        self.snapshot
            .prefix(&self.storage.spaces.meta, prefix)
            .map(move |row| Ok(Uuid::from_bytes(fixed(&row.key()?[len..])?)))
    }

    pub(super) fn purge_memories(
        &self,
        tx: &mut Tx<'_>,
        sessions: &BTreeSet<SessionId>,
        cursor: CommitCursor,
    ) -> Result<BTreeSet<Uuid>> {
        let spaces = &self.storage.spaces;
        let mut ids = BTreeSet::new();
        for &session in sessions {
            tx.remove(&spaces.meta, watermark_key(session));
            for id in self.memories_from_session(session) {
                ids.insert(id?);
            }
        }
        let mut events = Vec::with_capacity(ids.len());
        // Follow active replacements before deleting any intermediate link.
        for &id in &ids {
            let item = self
                .memory(id)?
                .ok_or(StoreError::Corrupt("missing sourced fact"))?;
            if !item.forgotten && !item.merges.is_empty() {
                self.storage
                    .restore_members(tx, &item, cursor, &ids, &mut events)?;
            }
        }
        for &id in &ids {
            let fact: Fact = get(tx, &spaces.facts, id.as_bytes())?
                .ok_or(StoreError::Corrupt("missing sourced fact"))?;
            self.storage.unindex(tx, &fact);
            tx.remove(&spaces.facts, id.as_bytes());
            events.push(fact.item.invalidation(Why::SourcePurged));
            for session in fact.lineage {
                tx.remove(&spaces.meta, source_key(session, id));
            }
        }
        spaces.append_events(tx, cursor, &events)?;
        Ok(ids)
    }
}

impl Store {
    /// An owner replay returns the same identity without issuing another
    /// cursor. Its receipt contains a keyed digest and ID, never erased text.
    pub fn commit_memory(
        &self,
        mutation: &Mutation,
        now_ms: u64,
    ) -> Result<(Option<CommitCursor>, Applied)> {
        let storage = &self.0;
        let spaces = &storage.spaces;
        let mut tx = storage
            .engine
            .write_tx()
            .durability(Some(PersistMode::SyncAll));
        let cursor = spaces.reserve_cursor(&mut tx)?;
        let mut write = Writer {
            events: Vec::new(),
            fenced: 0,
            redundant: 0,
            storage,
            cursor,
            now_ms,
        };
        let result = match mutation {
            Mutation::Owner { operation, edit } => {
                let key = [b"memory-op/".as_slice(), operation.as_bytes()].concat();
                let digest =
                    *blake3::keyed_hash(&storage.identity.digest_key, &serde_json::to_vec(edit)?)
                        .as_bytes();
                if let Some((prior, id)) = get::<(Digest, Uuid)>(&tx, &spaces.meta, &key)? {
                    if prior != digest {
                        return Err(StoreError::ReceiptConflict);
                    }
                    let item = self.snapshot().memory(id)?.ok_or(StoreError::Gone)?;
                    return Ok((None, Applied::Item(item)));
                }
                let item = write.owner(&mut tx, edit)?;
                tx.insert(&spaces.meta, key, serde_json::to_vec(&(digest, item.id))?);
                Applied::Item(item)
            }
            Mutation::ClearDistilled => {
                let mut count = 0;
                for row in storage.engine.read_tx().iter(&spaces.facts) {
                    let mut fact: Fact = decode(&row.value()?)?;
                    if fact.item.tier.owner().is_none() {
                        if !fact.item.forgotten {
                            write.forget(&mut tx, fact, Why::Cleared)?;
                            count += 1;
                        } else if fact.superseded_by.is_some() {
                            // Cleared unconfirmed suggestions stay retired so a
                            // later purge or undo cannot revive them.
                            fact.superseded_by = None;
                            tx.insert(
                                &spaces.facts,
                                fact.item.id.as_bytes(),
                                serde_json::to_vec(&fact)?,
                            );
                        }
                    }
                }
                Applied::Count(count)
            }
            Mutation::Distill(round) => {
                write.distill(&mut tx, round)?;
                write.proposals()
            }
            Mutation::Remember {
                source,
                class,
                text,
            } => {
                write.remember(&mut tx, *source, *class, text)?;
                // A skipped model proposal has no watermark to advance.
                if write.events.is_empty() {
                    return Ok((None, write.proposals()));
                }
                write.proposals()
            }
        };
        spaces.append_events(&mut tx, cursor, &write.events)?;
        spaces.update_hints(&mut tx, |h| h.memory = cursor)?;
        tx.commit()?;
        Ok((Some(cursor), result))
    }
}

struct Writer<'a> {
    fenced: usize,
    redundant: usize,
    events: Vec<MemoryEvent>,
    storage: &'a Storage,
    cursor: CommitCursor,
    now_ms: u64,
}

impl Writer<'_> {
    fn proposals(&self) -> Applied {
        Applied::Proposals(ProposalResult {
            changed: self.events.iter().map(MemoryEvent::fact).collect(),
            fenced: self.fenced,
            redundant: self.redundant,
        })
    }

    fn current(&self, tx: &Tx<'_>, id: Uuid, expected: Option<u64>) -> Result<Fact> {
        let fact: Fact =
            get(tx, &self.storage.spaces.facts, id.as_bytes())?.ok_or(StoreError::Gone)?;
        if expected.is_some_and(|v| v != fact.item.revision) {
            return Err(StoreError::MemoryConflict {
                current: fact.item.revision,
            });
        }
        if fact.item.forgotten {
            return Err(StoreError::Gone);
        }
        Ok(fact)
    }

    fn owner(&mut self, tx: &mut Tx<'_>, edit: &OwnerEdit) -> Result<Memory> {
        match edit {
            OwnerEdit::Add { class, scope, text } => {
                if !scope.valid_for(*class) {
                    return Err(StoreError::Invalid("invalid memory scope"));
                }
                let text = statement(text)?;
                tx.remove(&self.storage.spaces.meta, self.storage.fence_key(&text));
                self.save(
                    tx,
                    Target::Add(*class, scope.clone()),
                    text,
                    vec![],
                    Provenance::OwnerEdit,
                )
            }
            OwnerEdit::Revise { id, expected, text } => {
                let fact = self.current(tx, *id, *expected)?;
                if fact.pending_merge() {
                    return Err(StoreError::Invalid("confirm or reject the pending merge"));
                }
                self.save(
                    tx,
                    Target::Revise(fact),
                    statement(text)?,
                    vec![],
                    Provenance::OwnerEdit,
                )
            }
            OwnerEdit::Confirm { id, expected, text } => {
                let mut fact = self.current(tx, *id, Some(*expected))?;
                if fact.item.tier.owner().is_some() {
                    return Err(StoreError::Invalid("only a proposal can be confirmed"));
                }
                let members = self.confirm_members(tx, &fact.item)?;
                self.storage.unindex(tx, &fact);
                if let Some(text) = text {
                    fact.item.text = statement(text)?;
                }
                fact.item.tier = assign_tier(Provenance::Confirm);
                self.events.push(MemoryEvent::Confirmed { fact: *id });
                let item = self.persist(tx, fact)?;
                for member in members {
                    self.forget(tx, member, Why::Superseded(item.id))?;
                }
                Ok(item)
            }
            OwnerEdit::Forget { id, expected } => {
                let fact = self.current(tx, *id, *expected)?;
                if fact.pending_merge() {
                    self.storage.fence_merge(tx, &fact.item.merges);
                }
                self.forget(tx, fact, Why::OwnerForgot)
            }
            OwnerEdit::Unmerge { id, expected } => {
                let fact = self.current(tx, *id, Some(*expected))?;
                self.unmerge(tx, fact)
            }
        }
    }

    fn distill(&mut self, tx: &mut Tx<'_>, round: &Distillation) -> Result<()> {
        let spaces = &self.storage.spaces;
        let row = spaces.session(tx, round.session)?.ok_or(StoreError::Gone)?;
        let key = watermark_key(round.session);
        let previous = get::<Seq>(tx, &spaces.meta, &key)?.unwrap_or(0);
        if previous != round.from || round.through <= previous || round.through > row.state.seq {
            return Err(StoreError::Stale);
        }
        let end: Record = get(tx, &spaces.log, numbered(round.session, round.through))?
            .ok_or(StoreError::Corrupt("missing watermark entry"))?;
        if end.turn != 0 {
            let turn: TurnRecord = get(tx, &spaces.turns, numbered(round.session, end.turn))?
                .ok_or(StoreError::Corrupt("missing watermark turn"))?;
            if !matches!(turn.state, TurnState::Ended(_)) {
                return Err(StoreError::Stale);
            }
        }
        for change in &round.changes {
            self.distilled_change(tx, round, &row.head.spec, change)?;
        }
        tx.insert(&spaces.meta, key, serde_json::to_vec(&round.through)?);
        Ok(())
    }

    fn distilled_change(
        &mut self,
        tx: &mut Tx<'_>,
        round: &Distillation,
        spec: &SessionSpec,
        change: &DistilledChange,
    ) -> Result<()> {
        let project = spec.project.as_deref();
        let (target, text, seqs) = match change {
            DistilledChange::Add {
                class,
                text,
                sources,
            } => (Target::proposed(*class, project)?, text, sources),
            DistilledChange::Merge {
                merges,
                text,
                sources,
            } => {
                let Some(target) = self.merge_target(tx, round.session, project, merges)? else {
                    self.redundant += 1;
                    return Ok(());
                };
                (target, text, sources)
            }
            DistilledChange::Revise { id, expected, .. }
            | DistilledChange::Forget { id, expected } => {
                let fact = self.current(tx, *id, Some(*expected))?;
                if fact.cursor == self.cursor || !fact.item.scope.visible_in(project) {
                    return Err(StoreError::Invalid(
                        "distillation cannot change this memory",
                    ));
                }
                if self.storage.named_by_merge(tx, fact.item.class, &[*id])? {
                    self.redundant += 1;
                    return Ok(());
                }
                if fact.item.tier.owner().is_some() {
                    return Err(StoreError::Invalid(
                        "distillation cannot change Owner memory",
                    ));
                }
                let DistilledChange::Revise { text, sources, .. } = change else {
                    return self.forget(tx, fact, Why::Retracted).map(drop);
                };
                if fact.pending_merge() {
                    self.redundant += 1;
                    return Ok(());
                }
                (Target::Revise(fact), text, sources)
            }
        };
        let (sources, provenance) = self.citations(tx, round, spec.visible_from, &target, seqs)?;
        self.propose(tx, target, text, sources, provenance)
    }

    fn citations(
        &self,
        tx: &Tx<'_>,
        round: &Distillation,
        floor: Seq,
        target: &Target,
        seqs: &[Seq],
    ) -> Result<(Vec<Source>, Provenance)> {
        if seqs.len() > MAX_MEMORY_SOURCES
            || (seqs.is_empty() && !matches!(target, Target::Merge { .. }))
        {
            return Err(StoreError::Invalid("invalid source count"));
        }
        let mut sources = vec![];
        let mut includes_tool = false;
        for &seq in seqs {
            let source = Source {
                session: round.session,
                seq,
            };
            if seq <= round.from || seq > round.through || seq < floor || sources.contains(&source)
            {
                return Err(StoreError::Invalid("duplicate or out-of-window source"));
            }
            let row: Record = get(tx, &self.storage.spaces.log, numbered(round.session, seq))?
                .ok_or(StoreError::Corrupt("missing source entry"))?;
            match row.entry {
                Entry::Input {
                    author: Author::Owner,
                    ..
                }
                | Entry::Verdict {
                    by: Actor::Owner,
                    answer: Answer::DeclineWithReason(_),
                    ..
                } => {}
                Entry::Outcome {
                    result: ToolResult::Ok(_),
                    ..
                } if target.class() == FactClass::Knowledge => {
                    includes_tool = true;
                }
                _ => return Err(StoreError::Invalid("ineligible memory source")),
            }
            sources.push(source);
        }
        let provenance = match target {
            Target::Merge { tool_evidence, .. } => Provenance::Merged {
                includes_tool: includes_tool || *tool_evidence,
            },
            _ => Provenance::Distilled { includes_tool },
        };
        Ok((sources, provenance))
    }

    fn remember(
        &mut self,
        tx: &mut Tx<'_>,
        source: Source,
        class: FactClass,
        text: &str,
    ) -> Result<()> {
        let spaces = &self.storage.spaces;
        let session = spaces
            .session(tx, source.session)?
            .ok_or(StoreError::Gone)?;
        let spec = &session.head.spec;
        if source.seq < spec.visible_from || source.seq > session.state.seq || source.seq == 0 {
            return Err(StoreError::Invalid("invisible memory source"));
        }
        let input: Record = get(tx, &spaces.log, numbered(source.session, source.seq))?
            .ok_or(StoreError::Corrupt("missing memory input"))?;
        if input.turn != session.state.last_turn
            || !matches!(
                input.entry,
                Entry::Input {
                    author: Author::Owner,
                    ..
                }
            )
        {
            return Err(StoreError::Invalid(
                "remember requires the current Owner input",
            ));
        }
        let turn: TurnRecord = get(tx, &spaces.turns, numbered(source.session, input.turn))?
            .ok_or(StoreError::Corrupt("missing memory turn"))?;
        if turn.state != TurnState::Running {
            return Err(StoreError::Stale);
        }
        let target = Target::proposed(class, spec.project.as_deref())?;
        self.propose(tx, target, text, vec![source], Provenance::Remember)
    }

    /// An automated rewrite must not bypass the same fence as an add.
    /// Skipping the change still lets the rest of a round commit.
    fn propose(
        &mut self,
        tx: &mut Tx<'_>,
        target: Target,
        text: &str,
        sources: Vec<Source>,
        provenance: Provenance,
    ) -> Result<()> {
        let text = statement(text)?;
        if tx.contains_key(&self.storage.spaces.meta, self.storage.fence_key(&text))? {
            self.fenced += 1;
            return Ok(());
        }
        let mut except = Vec::new();
        if let Target::Merge { merges, class, .. } = &target {
            if tx.contains_key(
                &self.storage.spaces.meta,
                self.storage.merge_fence_key(merges),
            )? {
                self.fenced += 1;
                return Ok(());
            }
            except.extend(merges.iter().map(|basis| basis.id));
            if self.storage.named_by_merge(tx, *class, &except)? {
                self.redundant += 1;
                return Ok(());
            }
        }
        // Include a revision's own posting: rewriting it to the same
        // statement must not change its evidence, tier or revision.
        if self
            .storage
            .same_statement(tx, target.class(), target.scope(), &text, &except)?
        {
            self.redundant += 1;
            return Ok(());
        }
        self.save(tx, target, text, sources, provenance).map(drop)
    }

    fn save(
        &mut self,
        tx: &mut Tx<'_>,
        target: Target,
        text: String,
        sources: Vec<Source>,
        provenance: Provenance,
    ) -> Result<Memory> {
        let tier = assign_tier(provenance);
        let mut fact = match target {
            Target::Add(class, scope) => Fact::new(class, scope, tier),
            Target::Merge {
                merges,
                class,
                scope,
                lineage,
                ..
            } => {
                let mut fact = Fact::new(class, scope, tier);
                fact.item.merges = merges;
                for session in lineage {
                    fact.link(tx, &self.storage.spaces, session);
                }
                fact
            }
            Target::Revise(mut fact) => {
                self.storage.unindex(tx, &fact);
                fact.item.tier = tier;
                fact
            }
        };
        fact.tool_evidence = match provenance {
            Provenance::Distilled { includes_tool } | Provenance::Merged { includes_tool } => {
                includes_tool
            }
            Provenance::OwnerEdit | Provenance::Confirm | Provenance::Remember => {
                fact.tool_evidence
            }
        };
        fact.item.text = text;
        for source in &sources {
            fact.link(tx, &self.storage.spaces, source.session);
        }
        fact.item.sources = sources;
        let item = self.persist(tx, fact)?;
        self.events.push(if item.revision == 1 {
            MemoryEvent::Asserted {
                fact: item.id,
                class: item.class,
                tier,
                scope: item.scope.clone(),
            }
        } else {
            MemoryEvent::Revised {
                fact: item.id,
                revision: item.revision,
            }
        });
        Ok(item)
    }

    fn forget(&mut self, tx: &mut Tx<'_>, mut fact: Fact, why: Why) -> Result<Memory> {
        self.storage.unindex(tx, &fact);
        if why == Why::OwnerForgot {
            tx.insert(
                &self.storage.spaces.meta,
                self.storage.fence_key(&fact.item.text),
                [],
            );
        }
        fact.item.forgotten = true;
        self.events.push(fact.item.invalidation(why));
        if let Why::Superseded(id) = why {
            fact.superseded_by = Some(id);
            return self.storage.persist(tx, fact, self.cursor);
        }
        self.persist(tx, fact)
    }

    fn persist(&self, tx: &mut Tx<'_>, mut fact: Fact) -> Result<Memory> {
        fact.item.revised_at_ms = self.now_ms;
        self.storage.persist(tx, fact, self.cursor)
    }
}

impl Storage {
    // Archive and restore change visibility without redating the statement.
    fn persist(&self, tx: &mut Tx<'_>, mut fact: Fact, cursor: CommitCursor) -> Result<Memory> {
        fact.cursor = cursor;
        fact.item.revision = fact
            .item
            .revision
            .checked_add(1)
            .ok_or(StoreError::Invalid("memory revision exhausted"))?;
        if !fact.item.forgotten {
            self.index(tx, &fact);
        }
        tx.insert(
            &self.spaces.facts,
            fact.item.id.as_bytes(),
            serde_json::to_vec(&fact)?,
        );
        Ok(fact.item)
    }
}

fn statement(text: &str) -> Result<String> {
    if text.trim().is_empty() || text.len() > MAX_MEMORY_TEXT_BYTES {
        return Err(StoreError::Invalid("blank or oversized memory"));
    }
    Ok(text.to_owned())
}

enum Target {
    Add(FactClass, Scope),
    Revise(Fact),
    Merge {
        merges: Vec<MergeBasis>,
        class: FactClass,
        scope: Scope,
        lineage: BTreeSet<SessionId>,
        tool_evidence: bool,
    },
}

impl Target {
    fn proposed(class: FactClass, project: Option<&str>) -> Result<Self> {
        let scope = Scope::for_source(class, project)
            .ok_or(StoreError::Invalid("project memory requires a project"))?;
        Ok(Self::Add(class, scope))
    }

    fn class(&self) -> FactClass {
        match self {
            Self::Add(class, _) | Self::Merge { class, .. } => *class,
            Self::Revise(fact) => fact.item.class,
        }
    }

    fn scope(&self) -> &Scope {
        match self {
            Self::Add(_, scope) | Self::Merge { scope, .. } => scope,
            Self::Revise(fact) => &fact.item.scope,
        }
    }
}

impl Fact {
    fn link(&mut self, tx: &mut Tx<'_>, spaces: &Spaces, session: SessionId) {
        if self.lineage.insert(session) {
            tx.insert(&spaces.meta, source_key(session, self.item.id), []);
        }
    }

    fn pending_merge(&self) -> bool {
        !self.item.forgotten && self.item.tier.owner().is_none() && !self.item.merges.is_empty()
    }

    fn recallable(&self) -> bool {
        !self.item.forgotten && (!self.tool_evidence || self.item.tier.owner().is_some())
    }

    fn new(class: FactClass, scope: Scope, tier: Tier) -> Self {
        Self {
            item: Memory {
                id: Uuid::new_v4(),
                class,
                revision: 0,
                scope,
                tier,
                text: String::new(),
                sources: vec![],
                merges: vec![],
                forgotten: false,
                revised_at_ms: 0,
            },
            cursor: CommitCursor::default(),
            lineage: BTreeSet::new(),
            tool_evidence: false,
            superseded_by: None,
        }
    }
}
