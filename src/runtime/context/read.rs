use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextReadRequest {
    History {
        session: String,
        after: u64,
        limit: usize,
    },
    Source {
        session: String,
        sequence: u64,
        offset: u64,
        limit: usize,
    },
    Read {
        pin: RecordPin,
        offset: u64,
        limit: usize,
    },
    Inspect {
        pin: RecordPin,
    },
    Search {
        query: HistoryQuery,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSourcePage {
    pub pin: RecordPin,
    pub page: PayloadPage,
}

#[derive(Serialize)]
pub(crate) struct ContextTextPage {
    pub text: String,
    pub offset: u64,
    pub next_offset: Option<u64>,
    pub total_bytes: u64,
}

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

impl ContextCoordinator {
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
        let source = self.read_source(session, sequence, from, limit + 6).await?;
        Ok(text_page(source.page, from, offset, limit)?)
    }

    pub async fn read_source(
        &self,
        session: &str,
        sequence: u64,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<ContextSourcePage> {
        anyhow::ensure!(sequence > 0, "history sequence starts at one");
        let header = self
            .history(session, sequence - 1, 1)
            .await?
            .entries
            .into_iter()
            .next()
            .filter(|header| {
                header
                    .history
                    .as_ref()
                    .is_some_and(|history| history.sequence == sequence)
            })
            .ok_or_else(|| anyhow::anyhow!("unknown history position"))?;
        let page = self.read_payload(header.pin.clone(), offset, limit).await?;
        Ok(ContextSourcePage {
            pin: header.pin,
            page,
        })
    }

    pub async fn read_context(&self, request: ContextReadRequest) -> anyhow::Result<Value> {
        Ok(match request {
            ContextReadRequest::History {
                session,
                after,
                limit,
            } => serde_json::to_value(self.history(&session, after, limit).await?)?,
            ContextReadRequest::Source {
                session,
                sequence,
                offset,
                limit,
            } => serde_json::to_value(self.read_source(&session, sequence, offset, limit).await?)?,
            ContextReadRequest::Read { pin, offset, limit } => {
                serde_json::to_value(self.read_payload(pin, offset, limit).await?)?
            }
            ContextReadRequest::Inspect { pin } => {
                self.call(self.access(None, Actor::System), move |store| {
                    Ok(serde_json::to_value(store.read(&pin)?)?)
                })
                .await?
            }
            ContextReadRequest::Search { query } => {
                self.call(self.access(None, Actor::System), move |store| {
                    Ok(serde_json::to_value(store.search_history(query)?)?)
                })
                .await?
            }
        })
    }
}
