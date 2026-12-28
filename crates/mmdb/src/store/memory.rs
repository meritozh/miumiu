//! One current fact per memory. Keep provenance across revisions even when
//! an Owner rewrite clears the current citations. A session purge must still
//! withdraw every fact that ever depended on it.
mod index;
use super::*;
use miumiu_core::{
    decide::{TurnRecord, TurnState},
    entry::{Author, Entry, Record, ToolResult},
    session::Seq,
};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_MEMORY_TEXT_BYTES: usize = 1024;
pub const MAX_MEMORY_SOURCES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryClass {
    Personal,
    Knowledge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Owner,
    Distilled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub session: SessionId,
    pub seq: Seq,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub id: Uuid,
    pub class: MemoryClass,
    pub revision: u64,
    pub origin: Origin,
    pub text: String,
    pub sources: Vec<Source>,
    pub forgotten: bool,
    pub revised_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct Fact {
    item: Memory,
    cursor: CommitCursor,
    lineage: BTreeSet<SessionId>,
}

#[derive(Debug, Clone, Serialize)]
pub enum OwnerEdit {
    Add {
        class: MemoryClass,
        text: String,
    },
    Revise {
        id: Uuid,
        expected: Option<u64>,
        text: String,
    },
    Forget {
        id: Uuid,
        expected: Option<u64>,
    },
}

#[derive(Debug, Clone)]
pub enum DistilledChange {
    Add {
        class: MemoryClass,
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
    Owner { operation: Uuid, edit: OwnerEdit },
    ClearDistilled,
    Distill(Distillation),
}

#[derive(Debug)]
pub enum Applied {
    Item(Memory),
    Count(usize),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MemoryCursor {
    only: Option<MemoryClass>,
    class: MemoryClass,
    cursor: CommitCursor,
    id: Uuid,
}

#[derive(Debug)]
pub struct MemoryPage {
    pub memories: Vec<Memory>,
    pub next: Option<MemoryCursor>,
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

impl ReadView {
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
    ) -> Result<bool> {
        let spaces = &self.storage.spaces;
        let mut ids = BTreeSet::new();
        for &session in sessions {
            tx.remove(&spaces.meta, watermark_key(session));
            for id in self.memories_from_session(session) {
                ids.insert(id?);
            }
        }
        for &id in &ids {
            let fact: Fact = get(tx, &spaces.facts, id.as_bytes())?
                .ok_or(StoreError::Corrupt("missing sourced fact"))?;
            self.storage.unindex(tx, &fact);
            tx.remove(&spaces.facts, id.as_bytes());
            for session in fact.lineage {
                tx.remove(&spaces.meta, source_key(session, id));
            }
        }
        Ok(!ids.is_empty())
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
        let write = Writer {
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
                    let fact: Fact = decode(&row.value()?)?;
                    if fact.item.origin == Origin::Distilled && !fact.item.forgotten {
                        write.forget(&mut tx, fact)?;
                        count += 1;
                    }
                }
                Applied::Count(count)
            }
            Mutation::Distill(round) => {
                write.distill(&mut tx, round)?;
                Applied::Count(round.changes.len())
            }
        };
        spaces.update_hints(&mut tx, |h| h.memory = cursor)?;
        tx.commit()?;
        Ok((Some(cursor), result))
    }
}

struct Writer<'a> {
    storage: &'a Storage,
    cursor: CommitCursor,
    now_ms: u64,
}

impl Writer<'_> {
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

    fn owner(&self, tx: &mut Tx<'_>, edit: &OwnerEdit) -> Result<Memory> {
        match edit {
            OwnerEdit::Add { class, text } => self.save(tx, Fact::new(*class), text, vec![]),
            OwnerEdit::Revise { id, expected, text } => {
                let fact = self.current(tx, *id, *expected)?;
                self.save(tx, fact, text, vec![])
            }
            OwnerEdit::Forget { id, expected } => {
                let fact = self.current(tx, *id, *expected)?;
                self.forget(tx, fact)
            }
        }
    }

    fn distill(&self, tx: &mut Tx<'_>, round: &Distillation) -> Result<()> {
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
            self.distilled_change(tx, round, row.head.spec.visible_from, change)?;
        }
        tx.insert(&spaces.meta, key, serde_json::to_vec(&round.through)?);
        Ok(())
    }

    fn distilled_change(
        &self,
        tx: &mut Tx<'_>,
        round: &Distillation,
        floor: Seq,
        change: &DistilledChange,
    ) -> Result<()> {
        let target = |id, expected| {
            let fact = self.current(tx, id, Some(expected))?;
            if fact.item.origin != Origin::Distilled || fact.cursor == self.cursor {
                return Err(StoreError::Invalid(
                    "distillation cannot change this memory",
                ));
            }
            Ok(fact)
        };
        let (fact, text, seqs) = match change {
            DistilledChange::Add {
                class,
                text,
                sources,
            } => (Fact::new(*class), text, sources),
            DistilledChange::Revise {
                id,
                expected,
                text,
                sources,
            } => (target(*id, *expected)?, text, sources),
            DistilledChange::Forget { id, expected } => {
                return self.forget(tx, target(*id, *expected)?).map(drop)
            }
        };
        if !(1..=MAX_MEMORY_SOURCES).contains(&seqs.len()) {
            return Err(StoreError::Invalid("invalid source count"));
        }
        let mut sources = vec![];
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
                } => {}
                Entry::Outcome {
                    result: ToolResult::Ok(_),
                    ..
                } if fact.item.class == MemoryClass::Knowledge => {}
                _ => return Err(StoreError::Invalid("ineligible memory source")),
            }
            sources.push(source);
        }
        self.save(tx, fact, text, sources).map(drop)
    }

    fn save(
        &self,
        tx: &mut Tx<'_>,
        mut fact: Fact,
        text: &str,
        sources: Vec<Source>,
    ) -> Result<Memory> {
        if text.trim().is_empty() || text.len() > MAX_MEMORY_TEXT_BYTES {
            return Err(StoreError::Invalid("blank or oversized memory"));
        }
        if fact.item.revision != 0 {
            self.storage.unindex(tx, &fact);
        }
        fact.item.text = text.to_owned();
        fact.item.origin = if sources.is_empty() {
            Origin::Owner
        } else {
            Origin::Distilled
        };
        for source in &sources {
            if fact.lineage.insert(source.session) {
                tx.insert(
                    &self.storage.spaces.meta,
                    source_key(source.session, fact.item.id),
                    [],
                );
            }
        }
        fact.item.sources = sources;
        self.persist(tx, fact)
    }

    fn forget(&self, tx: &mut Tx<'_>, mut fact: Fact) -> Result<Memory> {
        self.storage.unindex(tx, &fact);
        fact.item.forgotten = true;
        self.persist(tx, fact)
    }

    fn persist(&self, tx: &mut Tx<'_>, mut fact: Fact) -> Result<Memory> {
        fact.cursor = self.cursor;
        fact.item.revised_at_ms = self.now_ms;
        fact.item.revision = fact
            .item
            .revision
            .checked_add(1)
            .ok_or(StoreError::Invalid("memory revision exhausted"))?;
        if !fact.item.forgotten {
            self.storage.index(tx, &fact);
        }
        tx.insert(
            &self.storage.spaces.facts,
            fact.item.id.as_bytes(),
            serde_json::to_vec(&fact)?,
        );
        Ok(fact.item)
    }
}

impl Fact {
    fn new(class: MemoryClass) -> Self {
        Self {
            item: Memory {
                id: Uuid::new_v4(),
                class,
                revision: 0,
                origin: Origin::Owner,
                text: String::new(),
                sources: vec![],
                forgotten: false,
                revised_at_ms: 0,
            },
            cursor: CommitCursor::default(),
            lineage: BTreeSet::new(),
        }
    }
}
