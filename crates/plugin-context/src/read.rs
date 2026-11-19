use mmdb::context::*;
use serde_json::Value;

pub use miumiu_contracts::context::{ContextReadRequest, ContextSourcePage, ContextTextPage};
pub fn text_page(
    page: PayloadPage,
    from: u64,
    offset: u64,
    limit: usize,
) -> ContextResult<ContextTextPage> {
    if !(4..=65536).contains(&limit) || offset < from || offset > page.total_bytes {
        return Err(ContextError::InvalidInput(
            "text page needs a valid offset and a limit of 4..=65536 bytes".into(),
        ));
    }
    let bytes = page.bytes;
    let mut start = (offset - from) as usize;
    while start > 0 && start < bytes.len() && bytes[start] & 0xc0 == 0x80 {
        start -= 1;
    }
    let mut end = (start + limit).min(bytes.len());
    while end > start && end < bytes.len() && bytes[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    let text = std::str::from_utf8(&bytes[start..end])
        .map_err(|error| ContextError::InvalidInput(format!("source is not UTF-8 text: {error}")))?
        .to_owned();
    let next = from + end as u64;
    Ok(ContextTextPage {
        text,
        offset: from + start as u64,
        next_offset: (next < page.total_bytes).then_some(next),
        total_bytes: page.total_bytes,
    })
}

pub fn source_at(
    store: &ContextStore<'_>,
    session: &str,
    sequence: u64,
    offset: u64,
    limit: usize,
) -> ContextResult<ContextSourcePage> {
    if sequence == 0 {
        return Err(ContextError::InvalidInput(
            "history sequence starts at one".into(),
        ));
    }
    let header = store
        .history(session, sequence - 1, 1)?
        .entries
        .into_iter()
        .next()
        .filter(|h| {
            h.history
                .as_ref()
                .is_some_and(|history| history.sequence == sequence)
        })
        .ok_or_else(|| ContextError::InvalidInput("unknown history position".into()))?;
    let page = store.read_payload(&header.pin, offset, limit)?;
    Ok(ContextSourcePage {
        pin: header.pin,
        page,
    })
}
pub trait ExecuteContextRead {
    fn execute(self, store: &ContextStore<'_>) -> ContextResult<Value>;
}
impl ExecuteContextRead for ContextReadRequest {
    /// The handle already carries the scopes and actor selected by the host.
    fn execute(self, store: &ContextStore<'_>) -> ContextResult<Value> {
        Ok(match self {
            Self::History {
                session,
                after,
                limit,
            } => serde_json::to_value(store.history(&session, after, limit)?)?,
            Self::Source {
                session,
                sequence,
                offset,
                limit,
            } => serde_json::to_value(source_at(store, &session, sequence, offset, limit)?)?,
            Self::Read { pin, offset, limit } => {
                serde_json::to_value(store.read_payload(&pin, offset, limit)?)?
            }
            Self::Inspect { pin } => serde_json::to_value(store.read(&pin)?)?,
            Self::Search { query } => serde_json::to_value(store.search_history(query)?)?,
        })
    }
}
