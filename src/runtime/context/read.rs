//! Paged reading of durable context originals and bounded UTF-8 text slices.
use super::*;

pub use miumiu_contracts::context::{ContextReadRequest, ContextSourcePage, ContextTextPage};

pub(super) fn text_page(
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

pub(super) fn source_at(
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

impl ContextCoordinator {
    pub async fn history(
        &self,
        session: &str,
        after: u64,
        limit: usize,
    ) -> anyhow::Result<HistoryPage> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            store.history(&session, after, limit)
        })
        .await
    }

    pub async fn read_payload(
        &self,
        pin: RecordPin,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<PayloadPage> {
        self.call(self.access(None, Actor::System), move |store| {
            store.read_payload(&pin, offset, limit)
        })
        .await
    }

    pub(crate) async fn read_json(&self, header: &RecordHeader) -> anyhow::Result<Value> {
        anyhow::ensure!(
            header.payload.bytes <= 512 * 1024,
            "original requires paged reading: {:?}",
            header.pin
        );
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let page = self
                .read_payload(header.pin.clone(), offset, MAX_PAYLOAD_PAGE_BYTES)
                .await?;
            bytes.extend(page.bytes);
            match page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// A terminal page starts and ends on complete UTF-8 characters. Byte reads
    /// remain unchanged for binary clients and exact reconstruction.
    pub(crate) async fn read_source_text(
        &self,
        session: &str,
        sequence: u64,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<ContextTextPage> {
        anyhow::ensure!(
            (4..=65536).contains(&limit),
            "text page limit must be 4..=65536 bytes"
        );
        let from = offset.saturating_sub(3);
        let session = session.to_owned();
        let source = self
            .call(self.access(None, Actor::System), move |store| {
                source_at(store, &session, sequence, from, limit + 6)
            })
            .await?;
        Ok(text_page(source.page, from, offset, limit)?)
    }

    pub async fn read_context(&self, request: ContextReadRequest) -> anyhow::Result<Value> {
        self.call(self.access(None, Actor::System), move |store| {
            Ok(match request {
                ContextReadRequest::History { session, after, limit } => {
                    serde_json::to_value(store.history(&session, after, limit)?)?
                }
                ContextReadRequest::Source { session, sequence, offset, limit } => {
                    serde_json::to_value(source_at(store, &session, sequence, offset, limit)?)?
                }
                ContextReadRequest::Read { pin, offset, limit } => {
                    serde_json::to_value(store.read_payload(&pin, offset, limit)?)?
                }
                ContextReadRequest::Inspect { pin } => serde_json::to_value(store.read(&pin)?)?,
                ContextReadRequest::Search { query } => {
                    serde_json::to_value(store.search_history(query)?)?
                }
            })
        })
        .await
    }
}
