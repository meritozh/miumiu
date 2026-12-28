//! Personal facts never enter the lexical streams. Apply the posting
//! budget before loading documents and the byte budget after ranking.
use super::*;
use crate::lexical::tokenize;
use std::{collections::BTreeMap, ops::Bound};

const MATCH_POSTINGS: usize = 4096;
const MAX_QUERY_BYTES: usize = 4096;
const MAX_MATCH_BYTES: usize = 64 * 1024;
const ORDER: &[u8] = b"memory-order/";

fn order(class: FactClass, cursor: CommitCursor, id: Uuid) -> Vec<u8> {
    let tag = match class {
        FactClass::Personal => 0,
        FactClass::Feedback => 1,
        FactClass::Project => 2,
        FactClass::Knowledge => 3,
    };
    [ORDER, &[tag], &(!cursor.0).to_be_bytes(), id.as_bytes()].concat()
}

impl Storage {
    // Keys are scope digest || term digest || fact UUID. Tag phrase and
    // token streams separately even when the query is one word.
    fn terms(&self, text: &str) -> Vec<[u8; 64]> {
        let digest = |bytes: &[u8]| blake3::keyed_hash(&self.identity.digest_key, bytes);
        let scope = digest(b"knowledge");
        let term = |kind, token: &str| {
            let mut prefix = [0; 64];
            prefix[..32].copy_from_slice(scope.as_bytes());
            prefix[32..].copy_from_slice(digest(&[&[kind], token.as_bytes()].concat()).as_bytes());
            prefix
        };
        let phrase = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let mut terms = vec![term(1, &phrase)];
        let tokens = tokenize(text).into_iter().collect::<BTreeSet<_>>();
        terms.extend(tokens.iter().map(|word| term(0, word)));
        terms
    }

    fn keys(&self, fact: &Fact, mut visit: impl FnMut(&Space, Vec<u8>)) {
        let item = &fact.item;
        visit(&self.spaces.meta, order(item.class, fact.cursor, item.id));
        if item.class == FactClass::Knowledge && item.scope == Scope::Global {
            for prefix in self.terms(&item.text) {
                visit(
                    &self.spaces.postings,
                    [prefix.as_slice(), item.id.as_bytes()].concat(),
                );
            }
        }
    }

    pub(super) fn index(&self, tx: &mut Tx<'_>, fact: &Fact) {
        self.keys(fact, |space, key| tx.insert(space, key, []));
    }

    pub(super) fn unindex(&self, tx: &mut Tx<'_>, fact: &Fact) {
        if !fact.item.forgotten {
            self.keys(fact, |space, key| tx.remove(space, key));
        }
    }
}

impl ReadView {
    /// Active personal memories first, newest revision first within class.
    pub fn memories(
        &self,
        only: Option<FactClass>,
        after: Option<MemoryCursor>,
        limit: usize,
    ) -> Result<MemoryPage> {
        if !(1..=100).contains(&limit)
            || after.is_some_and(|c| c.only != only || only.is_some_and(|class| c.class != class))
        {
            return Err(StoreError::Invalid("invalid memory page"));
        }
        let first = only.unwrap_or(FactClass::Personal);
        let last = only.unwrap_or(FactClass::Knowledge);
        let lower = match after {
            None => Bound::Included(order(first, CommitCursor(u64::MAX), Uuid::nil())),
            Some(c) => Bound::Excluded(order(c.class, c.cursor, c.id)),
        };
        let upper = Bound::Included(order(last, CommitCursor(0), Uuid::max()));
        let spaces = &self.storage.spaces;
        let mut rows = self.snapshot.range(&spaces.meta, (lower, upper));
        let mut memories = Vec::with_capacity(limit);
        let mut next = None;
        for row in rows.by_ref().take(limit) {
            let key = row.key()?;
            let id = Uuid::from_bytes(fixed(
                key.get(ORDER.len() + 9..)
                    .ok_or(StoreError::Corrupt("short memory key"))?,
            )?);
            let fact = self.indexed_fact(id)?;
            let class = fact.item.class;
            if order(class, fact.cursor, id) != key.as_ref() {
                return Err(StoreError::Corrupt("stale memory order"));
            }
            next = Some(MemoryCursor {
                only,
                class,
                cursor: fact.cursor,
                id,
            });
            memories.push(fact.item);
        }
        if rows.next().map(|r| r.key()).transpose()?.is_none() {
            next = None;
        }
        Ok(MemoryPage { memories, next })
    }

    fn indexed_fact(&self, id: Uuid) -> Result<Fact> {
        let fact: Fact = get(&self.snapshot, &self.storage.spaces.facts, id.as_bytes())?
            .ok_or(StoreError::Corrupt("missing indexed memory"))?;
        if fact.item.forgotten || fact.item.id != id {
            return Err(StoreError::Corrupt("invalid indexed memory"));
        }
        Ok(fact)
    }

    pub fn match_knowledge(&self, query: &str, max_bytes: usize) -> Result<Vec<Memory>> {
        if query.trim().is_empty()
            || query.len() > MAX_QUERY_BYTES
            || !(1..=MAX_MATCH_BYTES).contains(&max_bytes)
        {
            return Err(StoreError::Invalid("invalid bounded knowledge match"));
        }
        let postings = &self.storage.spaces.postings;
        let terms = self.storage.terms(query);
        let sample = (MATCH_POSTINGS / terms.len()).min(32);
        let mut streams = Vec::with_capacity(terms.len());
        for (i, term) in terms.into_iter().enumerate() {
            let mut count = 0;
            for row in self.snapshot.prefix(postings, term).take(sample) {
                row.key()?;
                count += 1;
            }
            streams.push((i != 0, count, term));
        }
        // The exact phrase first, then rare tokens before common ones.
        streams.sort_unstable();
        let mut budget = MATCH_POSTINGS;
        let mut hits = BTreeMap::<Uuid, (bool, usize)>::new();
        for (token, _, prefix) in streams {
            if budget == 0 {
                break;
            }
            for row in self.snapshot.prefix(postings, prefix).take(budget) {
                let key = row.key()?;
                let id = Uuid::from_bytes(fixed(&key[prefix.len()..])?);
                let hit = hits.entry(id).or_default();
                if token {
                    hit.1 += 1;
                } else {
                    hit.0 = true;
                }
                budget -= 1;
            }
        }
        let mut ranked = Vec::new();
        for (id, score) in hits {
            let fact = self.indexed_fact(id)?;
            if fact.item.class != FactClass::Knowledge {
                return Err(StoreError::Corrupt("personal fact in knowledge index"));
            }
            ranked.push(((score, fact.cursor, id), fact.item.text.len()));
        }
        ranked.sort_unstable_by_key(|(rank, _)| std::cmp::Reverse(*rank));
        let mut left = max_bytes;
        let mut results = vec![];
        for ((_, _, id), size) in ranked {
            if size <= left {
                left -= size;
                results.push(self.indexed_fact(id)?.item);
            }
        }
        Ok(results)
    }
}
