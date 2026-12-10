use crate::context::RecordPin;
use crate::database::{open_partition, DatabaseError, Result};
use crate::lexical::tokenize;
use crate::memory::RecordRef;
use crate::record_table::RecordKey;
use crate::Scope;
use fjall::{Batch, Keyspace, PartitionHandle};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const SAMPLE_BUDGET: usize = 4096;
const SAMPLES_PER_STREAM: usize = 32;
pub(crate) const MAX_DOCUMENT_TERMS: usize = 8192;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Audience {
    Owner(String),
    Operator,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum SearchRecord {
    Scoped(RecordPin),
    Evidence(RecordRef),
}

impl SearchRecord {
    fn audience(&self) -> Audience {
        match self {
            Self::Scoped(pin) => Audience::Owner(pin.record.owner.clone()),
            Self::Evidence(_) => Audience::Operator,
        }
    }
}

pub(crate) struct IndexedText<'a> {
    pub(crate) record: SearchRecord,
    pub(crate) scope: &'a Scope,
    pub(crate) text: &'a str,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Match {
    pub(crate) exact: bool,
    pub(crate) terms: usize,
}

pub(crate) struct Matches {
    pub(crate) records: BTreeMap<SearchRecord, Match>,
    pub(crate) examined: usize,
    pub(crate) truncated: bool,
}

#[derive(Serialize, Deserialize)]
struct Document {
    audience: Audience,
    scope: Scope,
    terms: Vec<Term>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Term {
    exact: bool,
    digest: [u8; 32],
}

/// One lexical index for recallable records. An audience and scope are part of
/// every stream prefix, so ineligible records cannot consume the query budget.
pub(crate) struct SearchIndex {
    postings: PartitionHandle,
    documents: PartitionHandle,
    key: [u8; 32],
}

impl SearchIndex {
    pub(crate) fn open(keyspace: &Keyspace, key: [u8; 32]) -> Result<Self> {
        Ok(Self {
            postings: open_partition(keyspace, "memory_postings_v1")?,
            documents: open_partition(keyspace, "memory_documents_v1")?,
            key,
        })
    }

    pub(crate) fn replace(
        &self,
        batch: &mut Batch,
        key: RecordKey,
        input: Option<IndexedText<'_>>,
    ) -> Result<()> {
        let key = key.into_bytes();
        if let Some(previous) = self.documents.get(&key).map_err(storage_error)? {
            let document: Document = serde_json::from_slice(&previous)?;
            let audience = audience_prefix(&document.audience, &document.scope);
            for term in document.terms {
                batch.remove(&self.postings, posting_key(&audience, term, &key));
            }
        }
        let Some(input) = input else {
            batch.remove(&self.documents, key);
            return Ok(());
        };

        let audience = input.record.audience();
        let prefix = audience_prefix(&audience, input.scope);
        let value = serde_json::to_vec(&input.record)?;
        let terms = self.terms(input.text, Some(MAX_DOCUMENT_TERMS));
        for &term in &terms {
            batch.insert(&self.postings, posting_key(&prefix, term, &key), &value);
        }
        let document = Document {
            audience,
            scope: input.scope.clone(),
            terms,
        };
        batch.insert(&self.documents, key, serde_json::to_vec(&document)?);
        Ok(())
    }

    pub(crate) fn find(
        &self,
        text: &str,
        audiences: &[Audience],
        scopes: &[Scope],
        budget: usize,
    ) -> Result<Matches> {
        let scopes: BTreeSet<_> = scopes.iter().collect();
        let streams: Vec<_> = audiences
            .iter()
            .flat_map(|audience| {
                scopes
                    .iter()
                    .map(move |scope| audience_prefix(audience, scope))
            })
            .collect();
        let terms = self.terms(text, None);
        let stream_count = terms.len().saturating_mul(streams.len()).max(1);
        let sample_limit = (SAMPLE_BUDGET / stream_count).min(SAMPLES_PER_STREAM);
        let mut ordered = Vec::with_capacity(terms.len());
        for term in terms {
            let sample = self.sample(term, &streams, sample_limit)?;
            ordered.push((term, sample));
        }
        ordered.sort_by_key(|(term, (capped, count))| (!term.exact, *capped, *count));

        let mut matches = Matches {
            records: BTreeMap::new(),
            examined: 0,
            truncated: false,
        };
        for (term, _) in ordered {
            for audience in &streams {
                let prefix = term_prefix(audience, term);
                for row in self.postings.prefix(prefix) {
                    if matches.examined == budget {
                        matches.truncated = true;
                        return Ok(matches);
                    }
                    let (_, value) = row.map_err(storage_error)?;
                    let record: SearchRecord = serde_json::from_slice(&value)?;
                    matches.examined += 1;
                    let hit = matches.records.entry(record).or_default();
                    if term.exact {
                        hit.exact = true;
                    } else {
                        hit.terms += 1;
                    }
                }
            }
        }
        Ok(matches)
    }

    fn sample(&self, term: Term, streams: &[Vec<u8>], limit: usize) -> Result<(bool, usize)> {
        let mut sampled = 0;
        let mut capped = false;
        for audience in streams {
            let mut count = 0;
            for row in self
                .postings
                .prefix(term_prefix(audience, term))
                .take(limit)
            {
                row.map_err(storage_error)?;
                count += 1;
            }
            sampled += count;
            capped |= count == limit;
        }
        Ok((capped, sampled))
    }

    fn terms(&self, text: &str, limit: Option<usize>) -> Vec<Term> {
        let mut distinct = BTreeSet::new();
        for token in tokenize(text) {
            distinct.insert(token);
            if limit.is_some_and(|limit| distinct.len() >= limit) {
                break;
            }
        }
        let mut terms: Vec<_> = distinct
            .iter()
            .map(|token| self.term(false, token))
            .collect();
        let exact = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if !exact.is_empty() {
            terms.push(self.term(true, &exact));
        }
        terms
    }

    fn term(&self, exact: bool, text: &str) -> Term {
        Term {
            exact,
            digest: *blake3::keyed_hash(&self.key, text.as_bytes()).as_bytes(),
        }
    }

    #[cfg(test)]
    pub(crate) fn clear(&self, batch: &mut Batch) -> Result<()> {
        for partition in [&self.postings, &self.documents] {
            for row in partition.iter() {
                let (key, _) = row.map_err(storage_error)?;
                batch.remove(partition, key);
            }
        }
        Ok(())
    }
}

fn audience_prefix(audience: &Audience, scope: &Scope) -> Vec<u8> {
    let mut prefix = Vec::new();
    match audience {
        Audience::Owner(owner) => {
            prefix.push(0);
            prefix.extend_from_slice(&(owner.len() as u32).to_be_bytes());
            prefix.extend_from_slice(owner.as_bytes());
        }
        Audience::Operator => prefix.push(1),
    }
    match scope {
        Scope::Personal => prefix.push(0),
        Scope::Session(id) => {
            prefix.push(1);
            prefix.extend_from_slice(&id.0.to_be_bytes());
        }
        Scope::Artifact(id) => {
            prefix.push(2);
            prefix.extend_from_slice(&id.0.to_be_bytes());
        }
    }
    prefix
}

fn term_prefix(audience: &[u8], term: Term) -> Vec<u8> {
    let mut key = audience.to_vec();
    key.push(u8::from(term.exact));
    key.extend(term.digest);
    key
}

fn posting_key(audience: &[u8], term: Term, record_key: &[u8]) -> Vec<u8> {
    let mut key = term_prefix(audience, term);
    key.extend_from_slice(record_key);
    key
}

fn storage_error(error: fjall::Error) -> DatabaseError {
    DatabaseError::Storage(error.to_string())
}
