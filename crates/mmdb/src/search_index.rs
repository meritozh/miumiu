use crate::context::RecordPin;
use crate::database::{open_partition, DatabaseError, Result};
use crate::lexical::tokenize;
use crate::record_table::RecordKey;
use crate::Scope;
use fjall::{Keyspace, OwnedWriteBatch};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const SAMPLE_BUDGET: usize = 4096;
const SAMPLES_PER_STREAM: usize = 32;
pub(crate) const MAX_DOCUMENT_TERMS: usize = 8192;

pub(crate) struct IndexedText<'a> {
    pub(crate) pin: RecordPin,
    pub(crate) scope: &'a Scope,
    pub(crate) text: &'a str,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Match {
    pub(crate) exact: bool,
    pub(crate) terms: usize,
}

pub(crate) struct Matches {
    pub(crate) records: BTreeMap<RecordPin, Match>,
    pub(crate) examined: usize,
    pub(crate) truncated: bool,
}

#[derive(Serialize, Deserialize)]
struct Document {
    owner: String,
    scope: Scope,
    terms: Vec<Term>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Term {
    exact: bool,
    digest: [u8; 32],
}

/// One lexical index for recallable records. An owner and scope are part of
/// every stream prefix, so ineligible records cannot consume the query budget.
pub(crate) struct SearchIndex {
    postings: Keyspace,
    documents: Keyspace,
    key: [u8; 32],
}

impl SearchIndex {
    pub(crate) fn open(keyspace: &fjall::Database, key: [u8; 32]) -> Result<Self> {
        Ok(Self {
            postings: open_partition(keyspace, "memory_postings_v1")?,
            documents: open_partition(keyspace, "memory_documents_v1")?,
            key,
        })
    }

    pub(crate) fn replace(
        &self,
        batch: &mut OwnedWriteBatch,
        key: RecordKey,
        input: Option<IndexedText<'_>>,
    ) -> Result<()> {
        let key = key.into_bytes();
        if let Some(previous) = self.documents.get(&key).map_err(storage_error)? {
            let document: Document = serde_json::from_slice(&previous)?;
            let stream = stream_prefix(&document.owner, &document.scope);
            for term in document.terms {
                batch.remove(&self.postings, posting_key(&stream, term, &key));
            }
        }
        let Some(input) = input else {
            batch.remove(&self.documents, key);
            return Ok(());
        };

        let owner = input.pin.record.owner.clone();
        let prefix = stream_prefix(&owner, input.scope);
        let value = serde_json::to_vec(&input.pin)?;
        let terms = self.terms(input.text, Some(MAX_DOCUMENT_TERMS));
        for &term in &terms {
            batch.insert(&self.postings, posting_key(&prefix, term, &key), &value);
        }
        let document = Document {
            owner,
            scope: input.scope.clone(),
            terms,
        };
        batch.insert(&self.documents, key, serde_json::to_vec(&document)?);
        Ok(())
    }

    pub(crate) fn find(
        &self,
        text: &str,
        owner: &str,
        scopes: &[Scope],
        budget: usize,
    ) -> Result<Matches> {
        let scopes: BTreeSet<_> = scopes.iter().collect();
        let streams: Vec<_> = scopes
            .iter()
            .map(|scope| stream_prefix(owner, scope))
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
            for stream in &streams {
                let prefix = term_prefix(stream, term);
                for row in self.postings.prefix(prefix) {
                    if matches.examined == budget {
                        matches.truncated = true;
                        return Ok(matches);
                    }
                    let value = row.value().map_err(storage_error)?;
                    let record: RecordPin = serde_json::from_slice(&value)?;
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
        for stream in streams {
            let mut count = 0;
            for row in self
                .postings
                .prefix(term_prefix(stream, term))
                .take(limit)
            {
                row.key().map_err(storage_error)?;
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
}

fn stream_prefix(owner: &str, scope: &Scope) -> Vec<u8> {
    let mut prefix = Vec::new();
    prefix.extend_from_slice(&(owner.len() as u32).to_be_bytes());
    prefix.extend_from_slice(owner.as_bytes());
    match scope {
        Scope::Personal => prefix.push(0),
        Scope::Session(id) => {
            prefix.push(1);
            prefix.extend_from_slice(&id.0.to_be_bytes());
        }
    }
    prefix
}

fn term_prefix(stream: &[u8], term: Term) -> Vec<u8> {
    let mut key = stream.to_vec();
    key.push(u8::from(term.exact));
    key.extend(term.digest);
    key
}

fn posting_key(stream: &[u8], term: Term, record_key: &[u8]) -> Vec<u8> {
    let mut key = term_prefix(stream, term);
    key.extend_from_slice(record_key);
    key
}

fn storage_error(error: fjall::Error) -> DatabaseError {
    DatabaseError::Storage(error.to_string())
}
