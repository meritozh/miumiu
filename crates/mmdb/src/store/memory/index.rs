//! Separate global knowledge for distillation from scoped model reads. Apply the posting
//! budget before loading documents and the byte budget after ranking.
use super::*;
use crate::lexical::tokenize;
use std::{collections::BTreeMap, ops::Bound};

const MATCH_POSTINGS: usize = 4096;
const MAX_QUERY_BYTES: usize = 4096;
const MAX_MATCH_BYTES: usize = 64 * 1024;
const ORDER: &[u8] = b"memory-order/";
const KNOWLEDGE: &[u8] = b"knowledge";

fn class_tag(class: FactClass) -> u8 {
    match class {
        FactClass::Personal => 0,
        FactClass::Feedback => 1,
        FactClass::Project => 2,
        FactClass::Knowledge => 3,
    }
}

fn review_tag(only: Option<FactClass>) -> u8 {
    only.map_or(4, |class| 5 + class_tag(class))
}

fn order(tag: u8, cursor: CommitCursor, id: Uuid) -> Vec<u8> {
    [ORDER, &[tag], &(!cursor.0).to_be_bytes(), id.as_bytes()].concat()
}

fn ordered_id(key: &[u8]) -> Result<Uuid> {
    Ok(Uuid::from_bytes(fixed(
        key.get(ORDER.len() + 9..)
            .ok_or(StoreError::Corrupt("short memory key"))?,
    )?))
}

fn partition(class: FactClass, scope: &Scope) -> Vec<u8> {
    serde_json::to_vec(&(class, scope)).expect("typed memory partition")
}

impl Storage {
    pub(super) fn named_by_merge(
        &self,
        tx: &Tx<'_>,
        class: FactClass,
        ids: &[Uuid],
    ) -> Result<bool> {
        let prefix = [ORDER, &[review_tag(Some(class))]].concat();
        for row in tx.prefix(&self.spaces.meta, prefix) {
            let id = ordered_id(&row.key()?)?;
            let fact: Fact = get(tx, &self.spaces.facts, id.as_bytes())?
                .ok_or(StoreError::Corrupt("missing review memory"))?;
            if fact.item.merges.is_empty()
                || !fact.item.merges.iter().any(|basis| ids.contains(&basis.id))
            {
                continue;
            }
            let mut active = true;
            for basis in &fact.item.merges {
                let member: Option<Fact> = get(tx, &self.spaces.facts, basis.id.as_bytes())?;
                if !member.is_some_and(|m| basis.holds(&m.item)) {
                    active = false;
                    break;
                }
            }
            if active {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Keys are scope digest || term digest || fact UUID. Tag phrase and
    // token streams separately even when the query is one word.
    fn term_prefix(&self, partition: &[u8]) -> impl Fn(u8, &str) -> [u8; 64] + '_ {
        let digest = move |bytes: &[u8]| blake3::keyed_hash(&self.identity.digest_key, bytes);
        let scope = digest(partition);
        move |kind, token: &str| {
            let mut prefix = [0; 64];
            prefix[..32].copy_from_slice(scope.as_bytes());
            prefix[32..].copy_from_slice(digest(&[&[kind], token.as_bytes()].concat()).as_bytes());
            prefix
        }
    }

    fn terms(&self, text: &str, partition: &[u8]) -> Vec<[u8; 64]> {
        let term = self.term_prefix(partition);
        let phrase = normalize_statement(text);
        let mut terms = vec![term(1, &phrase)];
        let tokens = tokenize(text).into_iter().collect::<BTreeSet<_>>();
        terms.extend(tokens.iter().map(|word| term(0, word)));
        terms
    }

    /// Every live global knowledge fact posts to KNOWLEDGE, even tool claims
    /// withheld from recall. Other classes and scopes use the scoped posting.
    /// Read the writer's view so earlier changes in this round count too.
    pub(super) fn same_statement(
        &self,
        tx: &Tx<'_>,
        class: FactClass,
        scope: &Scope,
        text: &str,
        except: &[Uuid],
    ) -> Result<bool> {
        let stream = match (class, scope) {
            (FactClass::Knowledge, Scope::Global) => KNOWLEDGE,
            _ => &partition(class, scope),
        };
        let phrase = self.term_prefix(stream)(1, &normalize_statement(text));
        for row in tx.prefix(&self.spaces.postings, phrase) {
            let id = Uuid::from_bytes(fixed(&row.key()?[phrase.len()..])?);
            if !except.contains(&id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn keys(&self, fact: &Fact, mut visit: impl FnMut(&Space, Vec<u8>)) {
        let item = &fact.item;
        let mut index_order = |tag| visit(&self.spaces.meta, order(tag, fact.cursor, item.id));
        index_order(class_tag(item.class));
        if item.tier.owner().is_none() {
            index_order(review_tag(None));
            index_order(review_tag(Some(item.class)));
        }
        let mut post = |partition: &[u8]| {
            for prefix in self.terms(&item.text, partition) {
                visit(
                    &self.spaces.postings,
                    [prefix.as_slice(), item.id.as_bytes()].concat(),
                );
            }
        };
        let global_knowledge = item.class == FactClass::Knowledge && item.scope == Scope::Global;
        if global_knowledge {
            post(KNOWLEDGE);
        }
        if fact.recallable() {
            post(&partition(item.class, &item.scope));
        } else if !global_knowledge {
            // A project-scoped knowledge merge may cite a tool too. Retain
            // only its exact posting for deduplication and withhold it below.
            let stream = partition(item.class, &item.scope);
            let phrase = self.term_prefix(&stream)(1, &normalize_statement(&item.text));
            visit(
                &self.spaces.postings,
                [phrase.as_slice(), item.id.as_bytes()].concat(),
            );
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
        self.memory_page(only, false, after, limit)
    }

    /// Pending proposals in reverse commit order, including across classes.
    pub fn memory_page(
        &self,
        only: Option<FactClass>,
        review: bool,
        after: Option<MemoryCursor>,
        limit: usize,
    ) -> Result<MemoryPage> {
        if !(1..=100).contains(&limit)
            || after.is_some_and(|c| {
                c.review != review || c.only != only || only.is_some_and(|class| c.class != class)
            })
        {
            return Err(StoreError::Invalid("invalid memory page"));
        }
        let tag = |class| {
            if review {
                review_tag(only)
            } else {
                class_tag(class)
            }
        };
        let first = tag(only.unwrap_or(FactClass::Personal));
        let last = tag(only.unwrap_or(FactClass::Knowledge));
        let lower = match after {
            None => Bound::Included(order(first, CommitCursor(u64::MAX), Uuid::nil())),
            Some(c) => Bound::Excluded(order(tag(c.class), c.cursor, c.id)),
        };
        let upper = Bound::Included(order(last, CommitCursor(0), Uuid::max()));
        let spaces = &self.storage.spaces;
        let mut rows = self.snapshot.range(&spaces.meta, (lower, upper));
        let mut memories = Vec::with_capacity(limit);
        let mut next = None;
        for row in rows.by_ref().take(limit) {
            let key = row.key()?;
            let id = ordered_id(&key)?;
            let fact = self.indexed_fact(id)?;
            let class = fact.item.class;
            if order(tag(class), fact.cursor, id) != key.as_ref()
                || only.is_some_and(|wanted| wanted != class)
                || (review && fact.item.tier.owner().is_some())
            {
                return Err(StoreError::Corrupt("stale memory order"));
            }
            next = Some(MemoryCursor {
                review,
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
        let terms = self.storage.terms(query, KNOWLEDGE);
        let hits = self.hits(
            terms
                .into_iter()
                .enumerate()
                .map(|(i, term)| (i != 0, term))
                .collect(),
        )?;
        let mut ranked = Vec::new();
        for (id, score) in hits {
            let fact = self.indexed_fact(id)?;
            if fact.item.class != FactClass::Knowledge || fact.item.scope != Scope::Global {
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

    /// Only allowed class and project partitions consume the posting budget.
    /// Rank within each trust level before the caller formats the excerpts.
    pub fn recall(
        &self,
        query: &str,
        only: Option<FactClass>,
        project: Option<&str>,
    ) -> Result<Vec<Memory>> {
        use FactClass::*;
        if query.trim().is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err(StoreError::Invalid("invalid recall query"));
        }
        let mut terms = vec![];
        let mut scopes = vec![Scope::Global];
        if let Some(project) = project {
            scopes.push(Scope::Project(project.to_owned()));
        }
        for class in [Personal, Feedback, Project, Knowledge] {
            if only.is_some_and(|wanted| wanted != class) {
                continue;
            }
            for scope in scopes.iter().filter(|scope| scope.valid_for(class)) {
                let stream = self.storage.terms(query, &partition(class, scope));
                terms.extend(
                    stream
                        .into_iter()
                        .enumerate()
                        .map(|(i, term)| (i != 0, term)),
                );
            }
        }
        let mut ranked = vec![];
        for (id, score) in self.hits(terms)? {
            let fact = self.indexed_fact(id)?;
            let item = &fact.item;
            if !item.scope.visible_in(project) || only.is_some_and(|c| c != item.class) {
                return Err(StoreError::Corrupt("invalid model memory posting"));
            }
            if !fact.recallable() {
                continue;
            }
            ranked.push((
                item.tier,
                matches!(item.scope, Scope::Project(_)),
                score,
                fact.cursor,
                id,
            ));
        }
        ranked.sort_unstable_by(|a, b| b.cmp(a));
        // Even a line containing only the full UUID consumes 36 bytes.
        ranked
            .into_iter()
            .take(miumiu_core::alignment::MAX_RECALL_BYTES / 36)
            .map(|(_, _, _, _, id)| Ok(self.indexed_fact(id)?.item))
            .collect()
    }

    fn hits(&self, terms: Vec<(bool, [u8; 64])>) -> Result<BTreeMap<Uuid, (bool, usize)>> {
        let postings = &self.storage.spaces.postings;
        let sample = (MATCH_POSTINGS / terms.len().max(1)).min(32);
        let mut streams = Vec::with_capacity(terms.len());
        for (token, term) in terms {
            let mut count = 0;
            for row in self.snapshot.prefix(postings, term).take(sample) {
                row.key()?;
                count += 1;
            }
            streams.push((token, count, term));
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
        Ok(hits)
    }
}
