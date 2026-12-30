//! Local Owner search. Each log owns its postings, including copied fork
//! entries. Only a read joins children to their actor root.
use super::*;
use crate::lexical::{is_cjk, tokenize};
use miumiu_core::{entry::Record, session::Seq};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const INDEX_BYTES: usize = 16 * 1024;
const EXCERPT_BYTES: usize = 160;
const SAMPLE_ROWS: usize = 1024;
const DRIVER_ROWS: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub struct SessionSearch {
    pub hits: Vec<SessionHit>,
    /// More driver postings existed than the scan budget allowed.
    pub truncated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SessionHit {
    pub root: SessionId,
    /// All terms were found in the title.
    pub title: bool,
    pub excerpt: Option<String>,
}

#[derive(Clone, Copy)]
enum Field {
    Title = 0,
    Text = 1,
}

impl Field {
    // Tokens cannot contain NUL. Complementing the UUID orders a token's
    // postings newest first within its field.
    fn posting_prefix(self, token: &[u8], exact: bool) -> Vec<u8> {
        let mut key = [&[0, self as u8][..], token].concat();
        if exact {
            key.push(0);
        }
        key
    }

    fn posting(self, id: SessionId, token: &[u8]) -> Vec<u8> {
        let mut key = self.posting_prefix(token, true);
        key.extend(id.0.as_bytes().map(|b| !b));
        key
    }

    fn forward(self, id: SessionId, token: &[u8]) -> Vec<u8> {
        [&[1][..], id.0.as_bytes(), &[self as u8], token].concat()
    }
}

fn owner_text(record: &Record) -> Option<String> {
    let mut text = String::new();
    for part in record.entry.owner_text()? {
        if !text.is_empty() {
            text.push('\n');
        }
        let end = part.floor_char_boundary(INDEX_BYTES - text.len());
        text.push_str(&part[..end]);
        if end < part.len() || text.len() == INDEX_BYTES {
            break;
        }
    }
    Some(text)
}

impl Spaces {
    pub(super) fn index_entries(&self, tx: &mut Tx<'_>, id: SessionId, entries: &[Record]) {
        // Appends are strictly ordered. Later occurrences replace the seq.
        for record in entries {
            if let Some(text) = owner_text(record) {
                self.index_terms(tx, id, Field::Text, &text, &record.seq.to_be_bytes());
            }
        }
    }

    pub(super) fn retitle(
        &self,
        tx: &mut Tx<'_>,
        id: SessionId,
        title: Option<&str>,
    ) -> Result<()> {
        self.remove_terms(tx, id, Field::Title)?;
        if let Some(title) = title {
            let title = &title[..title.floor_char_boundary(INDEX_BYTES)];
            self.index_terms(tx, id, Field::Title, title, &[]);
        }
        Ok(())
    }

    fn index_terms(&self, tx: &mut Tx<'_>, id: SessionId, field: Field, text: &str, value: &[u8]) {
        for word in tokenize(text).into_iter().collect::<BTreeSet<_>>() {
            tx.insert(
                &self.session_terms,
                field.posting(id, word.as_bytes()),
                value,
            );
            tx.insert(&self.session_terms, field.forward(id, word.as_bytes()), []);
        }
    }

    pub(super) fn remove_text(&self, tx: &mut Tx<'_>, id: SessionId) -> Result<()> {
        self.remove_terms(tx, id, Field::Text)
    }

    fn remove_terms(&self, tx: &mut Tx<'_>, id: SessionId, field: Field) -> Result<()> {
        let prefix = field.forward(id, &[]);
        for row in tx.prefix(&self.session_terms, &prefix) {
            let key = row.key()?;
            let token = &key[prefix.len()..];
            tx.remove(&self.session_terms, field.posting(id, token));
            tx.remove(&self.session_terms, key);
        }
        Ok(())
    }
}

struct Term {
    word: String,
    prefix: bool,
}

fn query_terms(query: &str) -> Vec<Term> {
    let tokens = tokenize(query);
    // A bigram implies both unigrams. Keep standalone CJK characters.
    let paired: BTreeSet<char> = tokens
        .iter()
        .filter(|s| s.starts_with(is_cjk) && s.chars().count() == 2)
        .flat_map(|s| s.chars())
        .collect();
    let prefix = query.ends_with(|c: char| !is_cjk(c) && (c.is_alphanumeric() || c == '_'));
    let mut seen = BTreeSet::new();
    tokens
        .iter()
        .filter(|s| !(s.chars().count() == 1 && s.starts_with(|c| paired.contains(&c))))
        .filter(|s| seen.insert(s.as_str()))
        .take(16)
        .map(|word| Term {
            word: word.clone(),
            prefix: prefix && tokens.last() == Some(word),
        })
        .collect()
}

#[derive(Default)]
struct Matches {
    titles: usize,
    latest: Option<(Seq, SessionId)>,
}

impl Matches {
    fn include_text(&mut self, id: SessionId, value: &[u8]) -> Result<()> {
        let seq = u64::from_be_bytes(fixed(value)?);
        self.latest = self.latest.max(Some((seq, id)));
        Ok(())
    }

    fn merge(&mut self, other: Self) {
        self.titles = self.titles.max(other.titles);
        self.latest = self.latest.max(other.latest);
    }
}

impl ReadView {
    /// AND within a session, ranked and de-duplicated by actor root. Never
    /// hydrate full sessions or read log content for discarded candidates.
    pub fn search_sessions(&self, query: &str, limit: usize) -> Result<SessionSearch> {
        let query = query.trim();
        if query.is_empty() || query.len() > 256 || !(1..=50).contains(&limit) {
            return Err(StoreError::Invalid("invalid session search"));
        }
        let mut terms = query_terms(query);
        if terms.is_empty() {
            return Ok(SessionSearch {
                hits: vec![],
                truncated: false,
            });
        }
        let driver = self.rarest(&terms)?;
        terms.swap(0, driver);
        let (candidates, truncated) = self.candidates(&terms[0])?;
        let mut roots = BTreeMap::<SessionId, Matches>::new();
        for (id, mut matches) in candidates {
            if !self.matches_terms(id, &terms[1..], &mut matches)? {
                continue;
            }
            let root = self
                .actor_root(id)?
                .ok_or(StoreError::Corrupt("search posting without session"))?;
            roots.entry(root).or_default().merge(matches);
        }
        let mut ranked: Vec<_> = roots.into_iter().collect();
        ranked.sort_unstable_by_key(|(root, m)| {
            std::cmp::Reverse((m.titles == terms.len(), m.titles, *root))
        });
        let mut hits = Vec::with_capacity(limit);
        for (root, matches) in ranked.into_iter().take(limit) {
            let title = matches.titles == terms.len();
            let excerpt = if title {
                None
            } else {
                let (seq, id) = matches
                    .latest
                    .ok_or(StoreError::Corrupt("missing text posting"))?;
                Some(self.excerpt(id, seq, &terms)?)
            };
            hits.push(SessionHit {
                root,
                title,
                excerpt,
            });
        }
        Ok(SessionSearch { hits, truncated })
    }

    fn postings<'a>(&'a self, term: &'a Term) -> impl Iterator<Item = (Field, fjall::Guard)> + 'a {
        [Field::Title, Field::Text]
            .into_iter()
            .flat_map(move |field| {
                let prefix = field.posting_prefix(term.word.as_bytes(), !term.prefix);
                self.snapshot
                    .prefix(&self.storage.spaces.session_terms, prefix)
                    .map(move |row| (field, row))
            })
    }

    fn rarest(&self, terms: &[Term]) -> Result<usize> {
        if terms.len() == 1 {
            return Ok(0);
        }
        let mut best = 0;
        let mut bound = SAMPLE_ROWS;
        for (i, term) in terms.iter().enumerate() {
            let mut count = 0;
            for (_, row) in self.postings(term).take(bound) {
                row.key()?;
                count += 1;
            }
            if count < bound {
                best = i;
                bound = count;
            }
            if bound == 0 {
                break;
            }
        }
        Ok(best)
    }

    fn candidates(&self, driver: &Term) -> Result<(BTreeMap<SessionId, Matches>, bool)> {
        let mut rows = self.postings(driver);
        let mut candidates = BTreeMap::<SessionId, Matches>::new();
        for (field, row) in rows.by_ref().take(DRIVER_ROWS) {
            let (key, value) = row.into_inner()?;
            let (_, suffix) = key
                .split_last_chunk::<16>()
                .filter(|(p, _)| p.len() > 3 && p.last() == Some(&0))
                .ok_or(StoreError::Corrupt("invalid session posting"))?;
            let id = SessionId(Uuid::from_bytes(suffix.map(|b| !b)));
            let hit = candidates.entry(id).or_default();
            match field {
                Field::Title => hit.titles = 1,
                Field::Text => hit.include_text(id, &value)?,
            }
        }
        let truncated = rows.next().map(|(_, row)| row.key()).transpose()?.is_some();
        Ok((candidates, truncated))
    }

    fn matches_terms(&self, id: SessionId, terms: &[Term], hit: &mut Matches) -> Result<bool> {
        for term in terms {
            let title = self.lookup(id, Field::Title, term)?.is_some();
            let text = self.lookup(id, Field::Text, term)?;
            if !title && text.is_none() {
                return Ok(false);
            }
            hit.titles += usize::from(title);
            if let Some(value) = text {
                hit.include_text(id, &value)?;
            }
        }
        Ok(true)
    }

    fn lookup(&self, id: SessionId, field: Field, term: &Term) -> Result<Option<fjall::UserValue>> {
        let space = &self.storage.spaces.session_terms;
        let word = term.word.as_bytes();
        if !term.prefix {
            return Ok(self.snapshot.get(space, field.posting(id, word))?);
        }
        let prefix = field.forward(id, word);
        let Some(row) = self.snapshot.prefix(space, &prefix).next() else {
            return Ok(None);
        };
        let key = row.key()?;
        let token = &key[prefix.len() - word.len()..];
        let value = self
            .snapshot
            .get(space, field.posting(id, token))?
            .ok_or(StoreError::Corrupt("missing session posting"))?;
        Ok(Some(value))
    }

    fn excerpt(&self, id: SessionId, seq: Seq, terms: &[Term]) -> Result<String> {
        let record: Record = get(&self.snapshot, &self.storage.spaces.log, numbered(id, seq))?
            .filter(|r: &Record| r.seq == seq)
            .ok_or(StoreError::Corrupt("missing search entry"))?;
        let text =
            owner_text(&record).ok_or(StoreError::Corrupt("search entry without Owner text"))?;
        let lower: String = text.chars().flat_map(char::to_lowercase).collect();
        let first = terms
            .iter()
            .filter_map(|term| lower.find(&term.word))
            .min()
            .unwrap_or(0);
        // Unicode case mapping can expand a character or change its byte width.
        let offset = text
            .char_indices()
            .flat_map(|(i, c)| c.to_lowercase().map(move |_| i))
            .nth(lower[..first].chars().count())
            .unwrap_or(0);
        let start = text.ceil_char_boundary(offset.saturating_sub(EXCERPT_BYTES / 4));
        let end = text.floor_char_boundary(start + EXCERPT_BYTES);
        Ok(text[start..end].to_owned())
    }
}
