use crate::context::search::validate_cursor;
use crate::context::storage::{decode, encode, record_key};
use crate::context::*;
use crate::memory::{
    MemoryError, MemoryResult, RecallCaseId, RecallCitation, ScopedMemory, MAX_RECALL_QUERY_BYTES,
};
use crate::search_index::{Audience, Match, Matches, SearchRecord};
use crate::Actor;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallBudget {
    pub max_candidates: usize,
    pub max_edges: usize,
    pub max_depth: usize,
    pub max_results: usize,
}

impl Default for RecallBudget {
    fn default() -> Self {
        Self {
            max_candidates: 4096,
            max_edges: 512,
            max_depth: 2,
            max_results: 12,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryQuery {
    pub text: String,
    pub seeds: Vec<ContextRef>,
    pub valid_at_ms: Option<i64>,
    pub budget: RecallBudget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryHit {
    pub record: ContextRecord,
    pub matched_terms: usize,
    pub path: Vec<RecordPin>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecall {
    pub hits: Vec<MemoryHit>,
    pub candidates_examined: usize,
    pub edges_examined: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPreview {
    pub pin: RecordPin,
    pub information: InformationKind,
    pub sources: Vec<RecordPin>,
    pub path: Vec<RecordPin>,
    pub excerpt: String,
    pub truncated: bool,
}

pub enum OperatorMemoryHit {
    Knowledge(MemoryPreview),
    Evidence(RecallCitation),
}

pub struct OperatorMemoryRecall {
    pub case_id: RecallCaseId,
    pub hits: Vec<OperatorMemoryHit>,
}

enum OperatorCandidate {
    Knowledge(RankedHit),
    Evidence(RecallCitation),
}

impl OperatorCandidate {
    fn score(&self) -> (bool, usize, Reverse<usize>, i64) {
        match self {
            Self::Knowledge(hit) => hit.score(),
            Self::Evidence(hit) => (
                hit.exact_match,
                hit.matched_term_count as usize,
                Reverse(0),
                hit.temporal.observed_at_ms,
            ),
        }
    }
}

struct RankedHit {
    pin: RecordPin,
    matched: Match,
    path: Vec<RecordPin>,
    recorded_at_ms: i64,
}

impl RankedHit {
    fn score(&self) -> (bool, usize, Reverse<usize>, i64) {
        (
            self.matched.exact,
            self.matched.terms,
            Reverse(self.path.len()),
            self.recorded_at_ms,
        )
    }
}

impl ScopedMemory<'_> {
    /// Lists current relations touching an endpoint, with direction, type and
    /// time filters. The cursor also advances across inaccessible or stale edges.
    pub fn relations(&self, query: RelationQuery) -> ContextResult<RelationPage> {
        if query.max_edges == 0 || query.max_edges > 4096 || query.limit == 0 || query.limit > 100 {
            return Err(ContextError::InvalidInput(
                "invalid bounded relation query".into(),
            ));
        }
        let mut memo = BTreeMap::new();
        let _guard = self.records.db.write_lock.lock();
        let endpoint = self.records.head_locked(&query.endpoint)?;
        if self
            .records
            .current_candidate(&endpoint.pin, query.valid_at_ms, &mut memo)?
            .is_none()
        {
            return Err(ContextError::Unavailable(query.endpoint));
        }
        if let Some(filter) = &query.type_filter {
            let header = self.records.head_locked(filter)?;
            if !matches!(
                self.type_definition_locked(&header.pin)?.kind,
                TypeKind::Relation { .. }
            ) {
                return Err(ContextError::InvalidInput(
                    "relation filter must name a relation type".into(),
                ));
            }
        }
        let prefix = record_key(&query.endpoint);
        let digest = self.records.digest(
            "relation-query-cursor",
            &(
                &query.endpoint,
                query.direction,
                &query.type_filter,
                query.valid_at_ms,
                &self.records.access.scopes,
            ),
        )?;
        let start = if let Some(cursor) = &query.cursor {
            validate_cursor(
                cursor.query_digest,
                digest,
                &cursor.key,
                &prefix,
                Some(16),
                "relation cursor belongs to a different query",
            )?;
            cursor.key.clone()
        } else {
            prefix.clone()
        };
        let mut page = RelationPage {
            relations: Vec::new(),
            cursor: None,
            edges_examined: 0,
        };
        for entry in self.records.parts.adjacency.range(start..) {
            let (key, bytes) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            if page.edges_examined == query.max_edges || page.relations.len() == query.limit {
                page.cursor = Some(RelationCursor {
                    query_digest: digest,
                    key: key.to_vec(),
                });
                break;
            }
            page.edges_examined += 1;
            let pin: RecordPin = decode(&bytes)?;
            let Some(header) =
                self.records
                    .current_candidate(&pin, query.valid_at_ms, &mut memo)?
            else {
                continue;
            };
            let endpoints = header.endpoints.as_ref().ok_or_else(|| {
                ContextError::Corrupt("adjacency points at a non-relation".into())
            })?;
            if endpoints.from != query.endpoint && endpoints.to != query.endpoint {
                return Err(ContextError::Corrupt("adjacency endpoint mismatch".into()));
            }
            let direction_matches = match query.direction {
                RelationDirection::Incoming => endpoints.to == query.endpoint,
                RelationDirection::Outgoing => endpoints.from == query.endpoint,
                RelationDirection::Both => true,
            };
            let type_matches = query.type_filter.as_ref().is_none_or(|filter| {
                header
                    .type_pin
                    .as_ref()
                    .is_some_and(|pin| pin.record == *filter)
            });
            if direction_matches && type_matches {
                page.relations.push(self.records.read_locked(&pin)?);
            }
        }
        Ok(page)
    }

    pub fn recall(&self, query: MemoryQuery) -> ContextResult<MemoryRecall> {
        let _guard = self.records.db.write_lock.lock();
        let (ranked, candidates_examined, edges_examined, truncated) = self.rank_context(&query)?;
        let hits = ranked
            .into_iter()
            .map(|hit| {
                Ok(MemoryHit {
                    record: self.records.read_locked(&hit.pin)?,
                    matched_terms: hit.matched.terms,
                    path: hit.path,
                })
            })
            .collect::<ContextResult<_>>()?;
        Ok(MemoryRecall {
            hits,
            candidates_examined,
            edges_examined,
            truncated,
        })
    }

    /// Query reusable knowledge and operator-visible evidence under one snapshot.
    pub fn recall_for_operator(&self, query: MemoryQuery) -> MemoryResult<OperatorMemoryRecall> {
        if self.records.access.actor != Actor::Operator {
            return Err(MemoryError::Unauthorized);
        }
        if query.text.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "recall requires lexical text".into(),
            ));
        }
        let _guard = self.records.db.write_lock.lock();
        let mut audiences = self.owner_audience();
        audiences.push(Audience::Operator);
        let matches = self.find_candidates(&query, &audiences)?;
        let (knowledge, _, _, _) = self.expand_graph(&query, &matches)?;
        let mut scopes = self.records.access.scopes.clone();
        scopes.sort();
        scopes.dedup();

        let mut ranked: Vec<_> = knowledge
            .into_iter()
            .map(OperatorCandidate::Knowledge)
            .collect();
        for (record, matched) in matches.records {
            if let SearchRecord::Evidence(record) = record {
                if let Some(hit) = self.evidence.recall_evidence_match(
                    record,
                    matched,
                    &scopes,
                    query.valid_at_ms,
                )? {
                    ranked.push(OperatorCandidate::Evidence(hit));
                }
            }
        }
        ranked.sort_by_key(|hit| Reverse(hit.score()));
        ranked.truncate(query.budget.max_results);

        let mut hits = Vec::with_capacity(ranked.len());
        for hit in ranked {
            match hit {
                OperatorCandidate::Knowledge(hit) => {
                    hits.push(OperatorMemoryHit::Knowledge(self.preview(hit, 512)?));
                }
                OperatorCandidate::Evidence(hit) => hits.push(OperatorMemoryHit::Evidence(hit)),
            }
        }
        let citations = hits.iter().filter_map(|hit| match hit {
            OperatorMemoryHit::Evidence(citation) => Some(citation),
            OperatorMemoryHit::Knowledge(_) => None,
        });
        let case_id = self.evidence.record_recall(&query, scopes, citations)?;
        Ok(OperatorMemoryRecall { case_id, hits })
    }

    /// Return ranked evidence previews. The compact JSON array (including delimiters)
    /// fits byte_budget; callers may expand a pin separately.
    pub fn recall_previews(
        &self,
        query: MemoryQuery,
        byte_budget: usize,
    ) -> ContextResult<Vec<MemoryPreview>> {
        if !(2..=MAX_PAYLOAD_PAGE_BYTES).contains(&byte_budget) {
            return Err(ContextError::InvalidInput(
                "invalid recall preview byte budget".into(),
            ));
        }
        let _guard = self.records.db.write_lock.lock();
        let (ranked, _, _, _) = self.rank_context(&query)?;
        let mut remaining = byte_budget - 2;
        let mut previews = Vec::new();
        for hit in ranked {
            let mut preview = self.preview(hit, 512.min(remaining))?;
            let allowance = remaining.saturating_sub(usize::from(!previews.is_empty()));
            // Keep a reference even when the excerpt or its list of citations cannot fit.
            loop {
                let length = encode(&preview)?.len();
                if length <= allowance {
                    remaining = allowance - length;
                    previews.push(preview);
                    break;
                }
                preview.truncated = true;
                if !preview.excerpt.is_empty() {
                    let mut end = preview.excerpt.len().saturating_sub(length - allowance);
                    while !preview.excerpt.is_char_boundary(end) {
                        end -= 1;
                    }
                    preview.excerpt.truncate(end);
                } else if preview.sources.len() > 1 {
                    preview.sources.pop();
                } else if !preview.path.is_empty() {
                    preview.path.clear();
                } else if !preview.sources.is_empty() {
                    preview.sources.pop();
                } else {
                    break;
                }
            }
        }
        Ok(previews)
    }

    fn preview(&self, hit: RankedHit, size: usize) -> ContextResult<MemoryPreview> {
        let header = self.records.header_locked(&hit.pin)?;
        let bytes = if size > 0 && header.pin.record.kind != RecordKind::History {
            self.records.payload_slice_locked(&header, 0, size)?.bytes
        } else {
            Vec::new()
        };
        Ok(MemoryPreview {
            truncated: (bytes.len() as u64) < header.payload.bytes,
            pin: hit.pin,
            information: header.information,
            sources: header.sources,
            path: hit.path,
            excerpt: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }

    fn rank_context(
        &self,
        query: &MemoryQuery,
    ) -> ContextResult<(Vec<RankedHit>, usize, usize, bool)> {
        let matches = self.find_candidates(query, &self.owner_audience())?;
        let (mut ranked, examined, edges, truncated) = self.expand_graph(query, &matches)?;
        ranked.sort_by(|left, right| {
            right
                .score()
                .cmp(&left.score())
                .then(left.pin.cmp(&right.pin))
        });
        let result_limit = ranked.len() > query.budget.max_results;
        ranked.truncate(query.budget.max_results);
        Ok((ranked, examined, edges, truncated || result_limit))
    }

    fn owner_audience(&self) -> Vec<Audience> {
        vec![Audience::Owner(self.records.access.owner.clone())]
    }

    fn find_candidates(
        &self,
        query: &MemoryQuery,
        audiences: &[Audience],
    ) -> ContextResult<Matches> {
        let budget = &query.budget;
        let max_query_bytes = if self.records.access.actor == Actor::Operator {
            MAX_RECALL_QUERY_BYTES
        } else {
            4096
        };
        if query.text.len() > max_query_bytes
            || query.seeds.len() > 64
            || budget.max_candidates == 0
            || budget.max_candidates > 4096
            || budget.max_edges > 4096
            || budget.max_depth > 8
            || budget.max_results == 0
            || budget.max_results > 100
        {
            return Err(ContextError::InvalidInput(
                "invalid bounded context query".into(),
            ));
        }
        let remaining = budget.max_candidates.saturating_sub(query.seeds.len());
        Ok(self.records.db.search.find(
            &query.text,
            audiences,
            &self.records.access.scopes,
            remaining,
        )?)
    }

    fn expand_graph(
        &self,
        query: &MemoryQuery,
        matches: &Matches,
    ) -> ContextResult<(Vec<RankedHit>, usize, usize, bool)> {
        let budget = &query.budget;
        let mut memo = BTreeMap::new();
        let mut candidates: BTreeMap<ContextRef, (RecordPin, Match, Vec<RecordPin>)> =
            BTreeMap::new();
        let mut candidates_examined = 0;
        let mut edges_examined = 0;
        let mut candidate_limit = matches.truncated;
        let mut edge_limit = false;

        for reference in &query.seeds {
            self.records.check_ref(reference)?;
            // Memories are recalled only through the memory queries.
            if reference.kind == RecordKind::Memory {
                continue;
            }
            if candidates_examined >= budget.max_candidates {
                candidate_limit = true;
                break;
            }
            let head = self.records.head_locked(reference)?;
            candidates_examined += 1;
            if self
                .records
                .current_candidate(&head.pin, query.valid_at_ms, &mut memo)?
                .is_some()
            {
                candidates.insert(reference.clone(), (head.pin, Match::default(), Vec::new()));
            }
        }
        candidates_examined += matches.examined;
        for (record, matched) in &matches.records {
            let SearchRecord::Scoped(pin) = record else {
                continue;
            };
            // Knowledge memories share the owner's lexical stream.
            if pin.record.kind == RecordKind::Memory {
                continue;
            }
            if self
                .records
                .current_candidate(pin, query.valid_at_ms, &mut memo)?
                .is_some()
            {
                candidates.insert(pin.record.clone(), (pin.clone(), *matched, Vec::new()));
            }
        }
        let mut starts: Vec<_> = candidates
            .iter()
            .map(|(reference, (_, score, _))| (reference.clone(), (score.exact, score.terms)))
            .collect();
        starts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut queue: VecDeque<_> = starts
            .into_iter()
            .map(|(reference, _)| (reference, Vec::<RecordPin>::new()))
            .collect();
        let mut visited: BTreeSet<_> = candidates.keys().cloned().collect();
        'expand: while let Some((reference, path)) = queue.pop_front() {
            if path.len() >= budget.max_depth {
                continue;
            }
            for item in self.records.parts.adjacency.prefix(record_key(&reference)) {
                if edges_examined == budget.max_edges {
                    edge_limit = true;
                    break 'expand;
                }
                let (_, bytes) = item?;
                edges_examined += 1;
                let edge: RecordPin = decode(&bytes)?;
                let Some(edge_header) =
                    self.records
                        .current_candidate(&edge, query.valid_at_ms, &mut memo)?
                else {
                    continue;
                };
                let endpoints = edge_header.endpoints.ok_or_else(|| {
                    ContextError::Corrupt("adjacency points at a non-relation".into())
                })?;
                let other = if endpoints.from == reference {
                    endpoints.to
                } else if endpoints.to == reference {
                    endpoints.from
                } else {
                    return Err(ContextError::Corrupt("adjacency endpoint mismatch".into()));
                };
                if !visited.insert(other.clone()) {
                    continue;
                }
                if candidates_examined >= budget.max_candidates {
                    candidate_limit = true;
                    break 'expand;
                }
                candidates_examined += 1;
                let head = self.records.head_locked(&other)?;
                if self
                    .records
                    .current_candidate(&head.pin, query.valid_at_ms, &mut memo)?
                    .is_none()
                {
                    continue;
                }
                let mut next_path = path.clone();
                next_path.push(edge);
                candidates.insert(
                    other.clone(),
                    (head.pin, Match::default(), next_path.clone()),
                );
                queue.push_back((other, next_path));
            }
        }
        let ranked: Vec<_> = candidates
            .into_values()
            .map(|(pin, score, path)| {
                let header = self.records.header_locked(&pin)?;
                Ok(RankedHit {
                    pin,
                    matched: score,
                    path,
                    recorded_at_ms: header.recorded_at_ms,
                })
            })
            .collect::<ContextResult<_>>()?;
        Ok((
            ranked,
            candidates_examined,
            edges_examined,
            candidate_limit || edge_limit,
        ))
    }
}
