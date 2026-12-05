use super::super::{RecordState, Scope};
use super::storage::*;
use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0x20000..=0x2fa1f)
}

fn terms(text: &str) -> BTreeSet<String> {
    let mut terms = BTreeSet::new();
    let mut word = String::new();
    let mut previous_cjk = None;
    for c in text.chars().flat_map(char::to_lowercase) {
        if is_cjk(c) {
            if !word.is_empty() {
                terms.insert(std::mem::take(&mut word));
            }
            terms.insert(c.to_string());
            if let Some(previous) = previous_cjk {
                terms.insert(format!("{previous}{c}"));
            }
            previous_cjk = Some(c);
        } else {
            previous_cjk = None;
            if c.is_alphanumeric() {
                word.push(c);
            } else if !word.is_empty() {
                terms.insert(std::mem::take(&mut word));
            }
        }
    }
    if !word.is_empty() {
        terms.insert(word);
    }
    terms
}

fn posting_prefix(owner: &str, scope: &Scope, term: [u8; 32]) -> ContextResult<Vec<u8>> {
    let mut key = owner_key(owner);
    segment(&mut key, &encode(scope)?);
    key.extend_from_slice(&term);
    Ok(key)
}

fn posting_key(
    owner: &str,
    scope: &Scope,
    term: [u8; 32],
    reference: &ContextRef,
) -> ContextResult<Vec<u8>> {
    let mut key = posting_prefix(owner, scope, term)?;
    key.push(kind_byte(reference.kind));
    key.extend_from_slice(&reference.id.0.to_be_bytes());
    Ok(key)
}

fn adjacency_key(endpoint: &ContextRef, relation: &ContextRef) -> Vec<u8> {
    let mut key = record_key(endpoint);
    key.extend_from_slice(&relation.id.0.to_be_bytes());
    key
}

fn prefix_table(needle: &[u8]) -> Vec<usize> {
    let mut table = vec![0; needle.len()];
    let mut matched = 0;
    for at in 1..needle.len() {
        while matched > 0 && needle[at] != needle[matched] {
            matched = table[matched - 1];
        }
        if needle[at] == needle[matched] {
            matched += 1;
        }
        table[at] = matched;
    }
    table
}

fn find_bytes(haystack: &[u8], needle: &[u8], table: &[usize]) -> Option<usize> {
    let mut matched = 0;
    for (at, byte) in haystack.iter().enumerate() {
        let byte = byte.to_ascii_lowercase();
        while matched > 0 && byte != needle[matched] {
            matched = table[matched - 1];
        }
        if byte == needle[matched] {
            matched += 1;
        }
        if matched == needle.len() {
            return Some(at + 1 - needle.len());
        }
    }
    None
}

struct RankedHit {
    pin: RecordPin,
    matched_terms: usize,
    path: Vec<RecordPin>,
    recorded_at_ms: i64,
}

impl ContextStore<'_> {
    pub(crate) fn replace_postings(
        &self,
        batch: &mut fjall::Batch,
        header: &RecordHeader,
        properties: Option<&Properties>,
    ) -> ContextResult<()> {
        let key = record_key(&header.pin.record);
        if let Some(previous) = self.parts.record_terms.get(&key)? {
            for term in decode::<Vec<[u8; 32]>>(&previous)? {
                batch.remove(
                    &self.parts.postings,
                    posting_key(&self.access.owner, &header.scope, term, &header.pin.record)?,
                );
            }
        }
        if let Some(properties) = properties {
            let text = serde_json::to_string(properties)?;
            let hashes: BTreeSet<_> = terms(&text)
                .into_iter()
                .map(|term| self.content_digest(term.as_bytes()))
                .collect();
            for hash in &hashes {
                batch.insert(
                    &self.parts.postings,
                    posting_key(&self.access.owner, &header.scope, *hash, &header.pin.record)?,
                    encode(&header.pin)?,
                );
            }
            batch.insert(&self.parts.record_terms, key, encode(&hashes)?);
        } else {
            batch.remove(&self.parts.record_terms, key);
        }
        Ok(())
    }

    pub(crate) fn replace_adjacency(
        &self,
        batch: &mut fjall::Batch,
        previous: Option<&RecordHeader>,
        header: &RecordHeader,
    ) -> ContextResult<()> {
        if let Some(previous) = previous {
            if let Some(endpoints) = &previous.endpoints {
                for endpoint in [&endpoints.from, &endpoints.to] {
                    batch.remove(
                        &self.parts.adjacency,
                        adjacency_key(endpoint, &previous.pin.record),
                    );
                }
            }
        }
        if header.state == RecordState::Active {
            if let Some(endpoints) = &header.endpoints {
                for endpoint in [&endpoints.from, &endpoints.to] {
                    batch.insert(
                        &self.parts.adjacency,
                        adjacency_key(endpoint, &header.pin.record),
                        encode(&header.pin)?,
                    );
                }
            }
        }
        Ok(())
    }

    pub(super) fn current_candidate(
        &self,
        pin: &RecordPin,
        at: Option<i64>,
        memo: &mut BTreeMap<(RecordPin, usize), usize>,
    ) -> ContextResult<Option<RecordHeader>> {
        let header = match self.header_locked(pin) {
            Ok(header) => header,
            Err(ContextError::AccessDenied | ContextError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        if at.is_some_and(|at| !header.temporal.contains_valid_time(at))
            || !self.available_memoized(pin, true, memo)?
        {
            return Ok(None);
        }
        if let Some(endpoints) = &header.endpoints {
            for endpoint in [&endpoints.from, &endpoints.to] {
                let endpoint = match self.head_locked(endpoint) {
                    Ok(header) => header,
                    Err(ContextError::AccessDenied | ContextError::NotFound(_)) => return Ok(None),
                    Err(error) => return Err(error),
                };
                if at.is_some_and(|at| !endpoint.temporal.contains_valid_time(at))
                    || !self.available_memoized(&endpoint.pin, true, memo)?
                {
                    return Ok(None);
                }
            }
        }
        Ok(Some(header))
    }

    /// Lists current relations touching an endpoint, with direction, type and
    /// time filters. The cursor also advances across inaccessible or stale edges.
    pub fn relations(&self, query: RelationQuery) -> ContextResult<RelationPage> {
        if query.max_edges == 0 || query.max_edges > 4096 || query.limit == 0 || query.limit > 100 {
            return Err(ContextError::InvalidInput(
                "invalid bounded relation query".into(),
            ));
        }
        let mut memo = BTreeMap::new();
        let _guard = self.db.write_lock.lock();
        let endpoint = self.head_locked(&query.endpoint)?;
        if self
            .current_candidate(&endpoint.pin, query.valid_at_ms, &mut memo)?
            .is_none()
        {
            return Err(ContextError::Unavailable(query.endpoint));
        }
        if let Some(filter) = &query.type_filter {
            let header = self.head_locked(filter)?;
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
        let digest = self.digest(
            "relation-query-cursor",
            &(
                &query.endpoint,
                query.direction,
                &query.type_filter,
                query.valid_at_ms,
                &self.access.scopes,
            ),
        )?;
        let start = if let Some(cursor) = &query.cursor {
            if cursor.query_digest != digest
                || !cursor.key.starts_with(&prefix)
                || cursor.key.len() != prefix.len() + 16
            {
                return Err(ContextError::InvalidInput(
                    "relation cursor belongs to a different query".into(),
                ));
            }
            cursor.key.clone()
        } else {
            prefix.clone()
        };
        let mut page = RelationPage {
            relations: Vec::new(),
            cursor: None,
            edges_examined: 0,
        };
        for entry in self.parts.adjacency.range(start..) {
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
            let Some(header) = self.current_candidate(&pin, query.valid_at_ms, &mut memo)? else {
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
                page.relations.push(self.read_locked(&pin)?);
            }
        }
        Ok(page)
    }

    pub fn recall(&self, query: ContextQuery) -> ContextResult<ContextRecall> {
        let _guard = self.db.write_lock.lock();
        let (ranked, trace) = self.rank_context(&query)?;
        let hits = ranked
            .into_iter()
            .map(|hit| {
                Ok(ContextHit {
                    record: self.read_locked(&hit.pin)?,
                    matched_terms: hit.matched_terms,
                    path: hit.path,
                })
            })
            .collect::<ContextResult<_>>()?;
        Ok(ContextRecall {
            hits,
            candidates_examined: trace.candidates_examined,
            edges_examined: trace.edges_examined,
            truncated: trace.candidate_limit || trace.edge_limit || trace.result_limit,
        })
    }

    pub fn explain_recall(&self, query: ContextQuery) -> ContextResult<RecallTrace> {
        let _guard = self.db.write_lock.lock();
        self.rank_context(&query).map(|(_, trace)| trace)
    }

    /// Return ranked evidence previews. The compact JSON array (including delimiters)
    /// fits byte_budget; callers may expand a pin separately.
    pub fn recall_previews(
        &self,
        query: ContextQuery,
        byte_budget: usize,
    ) -> ContextResult<Vec<ContextPreview>> {
        if !(2..=MAX_PAYLOAD_PAGE_BYTES).contains(&byte_budget) {
            return Err(ContextError::InvalidInput(
                "invalid recall preview byte budget".into(),
            ));
        }
        let _guard = self.db.write_lock.lock();
        let (ranked, _) = self.rank_context(&query)?;
        let mut remaining = byte_budget - 2;
        let mut previews = Vec::new();
        for hit in ranked {
            let header = self.header_locked(&hit.pin)?;
            let size = 512.min(remaining);
            let bytes = if size > 0 && header.pin.record.kind != RecordKind::History {
                self.payload_slice_locked(&header, 0, size)?.bytes
            } else {
                Vec::new()
            };
            let mut preview = ContextPreview {
                truncated: (bytes.len() as u64) < header.payload.bytes,
                pin: hit.pin,
                information: header.information,
                sources: header.sources,
                path: hit.path,
                excerpt: String::from_utf8_lossy(&bytes).into_owned(),
            };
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

    fn rank_context(&self, query: &ContextQuery) -> ContextResult<(Vec<RankedHit>, RecallTrace)> {
        let budget = &query.budget;
        if query.text.len() > 4096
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
        let mut memo = BTreeMap::new();
        let mut trace = RecallTrace::default();
        let mut candidates: BTreeMap<ContextRef, (RecordPin, usize, Vec<RecordPin>)> =
            BTreeMap::new();
        let mut candidates_examined = 0;
        let mut edges_examined = 0;

        for reference in &query.seeds {
            self.check_ref(reference)?;
            if candidates_examined >= budget.max_candidates {
                trace.candidate_limit = true;
                break;
            }
            let head = self.head_locked(reference)?;
            candidates_examined += 1;
            if self
                .current_candidate(&head.pin, query.valid_at_ms, &mut memo)?
                .is_some()
            {
                candidates.insert(reference.clone(), (head.pin, 0, Vec::new()));
            }
        }
        let tokens = terms(&query.text);
        // Cap frequency estimation independently of candidate validation. Large posting
        // lists tie at the cap; a rare term can be identified without traversing them.
        let streams = tokens.len().saturating_mul(self.access.scopes.len()).max(1);
        let sample_limit = (4096 / streams).min(32);
        for term in tokens {
            let mut sampled_postings = 0;
            let mut sample_capped = false;
            for scope in &self.access.scopes {
                let prefix = posting_prefix(
                    &self.access.owner,
                    scope,
                    self.content_digest(term.as_bytes()),
                )?;
                let mut count = 0;
                for entry in self.parts.postings.prefix(prefix).take(sample_limit) {
                    entry?;
                    count += 1;
                }
                sampled_postings += count;
                sample_capped |= count == sample_limit;
            }
            trace.terms.push(RecallTerm {
                term,
                sampled_postings,
                sample_capped,
                examined: 0,
            });
        }
        trace
            .terms
            .sort_by_key(|t| (t.sample_capped, t.sampled_postings));
        'postings: for term in &mut trace.terms {
            for scope in &self.access.scopes {
                for item in self.parts.postings.prefix(posting_prefix(
                    &self.access.owner,
                    scope,
                    self.content_digest(term.term.as_bytes()),
                )?) {
                    if candidates_examined >= budget.max_candidates {
                        trace.candidate_limit = true;
                        break 'postings;
                    }
                    let (_, value) = item?;
                    let pin: RecordPin = decode(&value)?;
                    candidates_examined += 1;
                    term.examined += 1;
                    if self
                        .current_candidate(&pin, query.valid_at_ms, &mut memo)?
                        .is_none()
                    {
                        continue;
                    }
                    let entry =
                        candidates
                            .entry(pin.record.clone())
                            .or_insert((pin, 0, Vec::new()));
                    entry.1 += 1;
                }
            }
        }
        let mut starts: Vec<_> = candidates
            .iter()
            .map(|(reference, (_, score, _))| (reference.clone(), *score))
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
            for item in self.parts.adjacency.prefix(record_key(&reference)) {
                if edges_examined == budget.max_edges {
                    trace.edge_limit = true;
                    break 'expand;
                }
                let (_, bytes) = item?;
                edges_examined += 1;
                let edge: RecordPin = decode(&bytes)?;
                let Some(edge_header) =
                    self.current_candidate(&edge, query.valid_at_ms, &mut memo)?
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
                    trace.candidate_limit = true;
                    break 'expand;
                }
                candidates_examined += 1;
                let head = self.head_locked(&other)?;
                if self
                    .current_candidate(&head.pin, query.valid_at_ms, &mut memo)?
                    .is_none()
                {
                    continue;
                }
                let mut next_path = path.clone();
                next_path.push(edge);
                candidates.insert(other.clone(), (head.pin, 0, next_path.clone()));
                queue.push_back((other, next_path));
            }
        }
        let mut ranked: Vec<_> = candidates
            .into_values()
            .map(|(pin, score, path)| {
                let header = self.header_locked(&pin)?;
                Ok(RankedHit {
                    pin,
                    matched_terms: score,
                    path,
                    recorded_at_ms: header.recorded_at_ms,
                })
            })
            .collect::<ContextResult<_>>()?;
        ranked.sort_by(|a, b| {
            b.matched_terms
                .cmp(&a.matched_terms)
                .then(a.path.len().cmp(&b.path.len()))
                .then(b.recorded_at_ms.cmp(&a.recorded_at_ms))
                .then(a.pin.cmp(&b.pin))
        });
        trace.result_limit = ranked.len() > budget.max_results;
        ranked.truncate(budget.max_results);
        trace.candidates_examined = candidates_examined;
        trace.edges_examined = edges_examined;
        Ok((ranked, trace))
    }

    /// Exact substring search over raw bytes, ASCII case-insensitive. A cursor
    /// resumes bounded chunk scans, including matches across chunk boundaries.
    pub fn search_history(&self, query: HistoryQuery) -> ContextResult<HistorySearch> {
        if query.text.is_empty()
            || query.text.len() > 4096
            || query.limit == 0
            || query.limit > 100
            || query.max_events == 0
            || query.max_events > 4096
            || query.max_bytes < query.text.len() * 2
            || query.max_bytes > 16 * 1024 * 1024
        {
            return Err(ContextError::InvalidInput(
                "invalid bounded history query".into(),
            ));
        }
        if let Some(session) = &query.session {
            validate_name(session, "session")?;
        }
        let _guard = self.db.write_lock.lock();
        let needle = query.text.as_bytes().to_ascii_lowercase();
        let table = prefix_table(&needle);
        let digest = self.digest(
            "history-search-cursor",
            &(&query.text, &query.session, &self.access.scopes),
        )?;
        let prefix = query.session.as_ref().map_or_else(
            || owner_key(&self.access.owner),
            |session| session_key(&self.access.owner, session),
        );
        let start = if let Some(cursor) = &query.cursor {
            if cursor.query_digest != digest || !cursor.key.starts_with(&prefix) {
                return Err(ContextError::InvalidInput(
                    "history cursor belongs to a different query".into(),
                ));
            }
            cursor.key.clone()
        } else {
            prefix.clone()
        };
        let mut result = HistorySearch {
            matches: Vec::new(),
            cursor: None,
            bytes_examined: 0,
            events_examined: 0,
        };
        for entry in self.parts.history_order.range(start.clone()..) {
            let (key, reference) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let mut offset = query
                .cursor
                .as_ref()
                .filter(|cursor| cursor.key.as_slice() == key.as_ref())
                .map_or(0, |cursor| cursor.offset);
            if result.events_examined == query.max_events || result.matches.len() == query.limit {
                result.cursor = Some(HistorySearchCursor {
                    query_digest: digest,
                    key: key.to_vec(),
                    offset,
                });
                return Ok(result);
            }
            result.events_examined += 1;
            let header = match self.head_locked(&decode(&reference)?) {
                Ok(header) => header,
                Err(ContextError::AccessDenied) => continue,
                Err(error) => return Err(error),
            };
            if !self.available_locked(&header.pin, false)? {
                continue;
            }
            if offset > header.payload.bytes {
                return Err(ContextError::InvalidInput(
                    "history cursor exceeds payload length".into(),
                ));
            }
            while header.payload.bytes - offset >= needle.len() as u64 {
                let remaining = query.max_bytes - result.bytes_examined;
                if remaining < needle.len() {
                    result.cursor = Some(HistorySearchCursor {
                        query_digest: digest,
                        key: key.to_vec(),
                        offset,
                    });
                    return Ok(result);
                }
                let page = self.payload_slice_locked(
                    &header,
                    offset,
                    remaining.min(MAX_PAYLOAD_PAGE_BYTES),
                )?;
                result.bytes_examined += page.bytes.len();
                if let Some(at) = find_bytes(&page.bytes, &needle, &table) {
                    result.matches.push(HistoryMatch {
                        header: header.clone(),
                        byte_offset: offset + at as u64,
                    });
                    break;
                }
                if page.next_offset.is_none() {
                    break;
                }
                offset += (page.bytes.len() - needle.len() + 1) as u64;
            }
        }
        Ok(result)
    }
}
