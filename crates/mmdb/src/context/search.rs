use crate::search_index::{IndexedText, SearchRecord};
use crate::RecordState;
use super::storage::*;
use super::*;
use std::collections::{BTreeMap, BTreeSet};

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

/// The session of a history order key: the owner's order prefix, then the
/// length-prefixed session, then an 8-byte sequence.
fn order_key_session(key: &[u8], sessions_at: usize) -> ContextResult<&str> {
    let corrupt = || ContextError::Corrupt("invalid history order key".into());
    let tail = key.get(sessions_at..key.len().checked_sub(8).ok_or_else(corrupt)?).ok_or_else(corrupt)?;
    let length = tail.get(..4).and_then(|bytes| bytes.try_into().ok()).map(u32::from_be_bytes).ok_or_else(corrupt)?;
    if length as usize != tail.len() - 4 {
        return Err(corrupt());
    }
    std::str::from_utf8(&tail[4..]).map_err(|_| corrupt())
}

pub(crate) fn validate_cursor(
    cursor_digest: [u8; 32],
    expected_digest: [u8; 32],
    key: &[u8],
    prefix: &[u8],
    exact_tail: Option<usize>,
    msg: &str,
) -> ContextResult<()> {
    if cursor_digest != expected_digest
        || !key.starts_with(prefix)
        || exact_tail.is_some_and(|n| key.len() != prefix.len() + n)
    {
        return Err(ContextError::InvalidInput(msg.into()));
    }
    Ok(())
}

impl ContextStore<'_> {
    pub(crate) fn replace_postings(
        &self,
        batch: &mut fjall::Batch,
        header: &RecordHeader,
        properties: Option<&Properties>,
    ) -> ContextResult<()> {
        let text = properties.map(serde_json::to_string).transpose()?;
        let input = text.as_deref().map(|text| IndexedText {
            record: SearchRecord::Scoped(header.pin.clone()),
            scope: &header.scope,
            text,
        });
        self.db.search.replace(batch, table_key(&header.pin.record), input)?;
        Ok(())
    }

    pub(crate) fn replace_adjacency(
        &self,
        batch: &mut fjall::Batch,
        previous: Option<&RecordHeader>,
        header: &RecordHeader,
    ) -> ContextResult<()> {
        if let Some(endpoints) = previous.and_then(|p| p.endpoints.as_ref()) {
            let rel = &previous.expect("checked").pin.record;
            for endpoint in [&endpoints.from, &endpoints.to] {
                batch.remove(&self.parts.adjacency, adjacency_key(endpoint, rel));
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
        if let Some(topic_id) = &query.topic_id {
            validate_name(topic_id, "topic")?;
        }
        let _guard = self.db.write_lock.lock();
        let needle = query.text.as_bytes().to_ascii_lowercase();
        let table = prefix_table(&needle);
        let digest = self.digest(
            "history-search-cursor",
            &(&query.text, &query.session, &query.topic_id, &self.access.scopes),
        )?;
        let prefix = meta_key(
            TAG_HISTORY_ORDER,
            &query.session.as_ref().map_or_else(
                || owner_key(&self.access.owner),
                |session| session_key(&self.access.owner, session),
            ),
        );
        let start = if let Some(cursor) = &query.cursor {
            validate_cursor(
                cursor.query_digest,
                digest,
                &cursor.key,
                &prefix,
                None,
                "history cursor belongs to a different query",
            )?;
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
        let sessions_at = meta_key(TAG_HISTORY_ORDER, &owner_key(&self.access.owner)).len();
        let mut start = start;
        // The last session seen and whether it is active, so each session's
        // state is read once and an ended session is skipped with one seek.
        let mut seen: Option<(Vec<u8>, bool)> = None;
        'sessions: loop {
            for entry in self.parts.meta.range(start.clone()..) {
                let (key, reference) = entry?;
                if !key.starts_with(&prefix) {
                    break 'sessions;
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
                let session = &key[..key.len().saturating_sub(8)];
                if seen.as_ref().is_none_or(|(prefix, _)| prefix.as_slice() != session) {
                    let active = self.session_state_locked(order_key_session(&key, sessions_at)?)?
                        == SessionState::Active;
                    seen = Some((session.to_vec(), active));
                }
                if seen.as_ref().is_some_and(|(_, active)| !active) {
                    // Every order key of a session is its prefix plus 8 bytes.
                    start = session.to_vec();
                    start.extend_from_slice(&[0xff; 9]);
                    continue 'sessions;
                }
                let header = match self.head_locked(&decode(&reference)?) {
                    Ok(header) => header,
                    Err(ContextError::AccessDenied) => continue,
                    Err(error) => return Err(error),
                };
                if !self.available_locked(&header.pin, false)? {
                    continue;
                }
                if let Some(expected_topic) = &query.topic_id {
                    if header.history.as_ref().and_then(|h| h.topic_id.as_deref())
                        != Some(expected_topic.as_str())
                    {
                        continue;
                    }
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
            break;
        }
        Ok(result)
    }
}

impl ContextStore<'_> {
    pub(crate) fn current_candidate(
        &self,
        pin: &RecordPin,
        at: Option<i64>,
        memo: &mut BTreeMap<(RecordPin, usize), usize>,
    ) -> ContextResult<Option<RecordHeader>> {
        let mut available = |p: &RecordPin| {
            self.available_walk(
                p,
                EvidenceView::Current { revising: None },
                0,
                &mut 0,
                &mut BTreeSet::new(),
                memo,
            )
        };
        let header = match self.header_locked(pin) {
            Ok(header) => header,
            Err(ContextError::AccessDenied | ContextError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        if at.is_some_and(|at| !header.temporal.contains_valid_time(at)) || !available(pin)? {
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
                    || !available(&endpoint.pin)?
                {
                    return Ok(None);
                }
            }
        }
        Ok(Some(header))
    }
}
