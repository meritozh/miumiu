//! Human text and raw payloads have distinct offsets and lengths. Structured
//! notes expose their text property; history remains verbatim, including JSON.
use super::*;
use mmdb::context::{PayloadPage, RecordBody, RecordKind, RecordPin};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkText {
    pub pin: RecordPin,
    pub text: String,
    pub total_bytes: u64,
    pub next_offset: Option<u64>,
    pub unavailable: Option<String>,
}

impl WorkRuntime {
    pub fn read_text(
        &self,
        work: miumiu_core::WorkId,
        pin: &RecordPin,
        offset: u64,
        limit: usize,
    ) -> WorkResult<PayloadPage> {
        self.content_record(work, pin)?;
        text_page(&self.engine, pin, offset, limit)
    }

    pub(super) fn text_preview(
        &self,
        work: miumiu_core::WorkId,
        pin: &RecordPin,
        limit: usize,
    ) -> WorkResult<WorkText> {
        if limit == 0 {
            return Ok(WorkText {
                pin: pin.clone(),
                text: String::new(),
                total_bytes: 0,
                next_offset: Some(0),
                unavailable: None,
            });
        }
        let page = text_page(&self.engine, pin, 0, limit);
        match page {
            Ok(page) => {
                // A byte boundary can split UTF-8. Leave that suffix for the next
                // read rather than introducing replacement characters into a title.
                let valid =
                    std::str::from_utf8(&page.bytes).map_or_else(|e| e.valid_up_to(), |s| s.len());
                let next_offset = if valid < page.bytes.len() {
                    Some(valid as u64)
                } else {
                    page.next_offset
                };
                Ok(WorkText {
                    pin: pin.clone(),
                    text: String::from_utf8(page.bytes[..valid].to_vec())
                        .map_err(|_| WorkError::Invalid("non UTF-8 work text"))?,
                    total_bytes: page.total_bytes,
                    next_offset,
                    unavailable: None,
                })
            }
            Err(error) => {
                let _ = work;
                Ok(WorkText {
                    pin: pin.clone(),
                    text: String::new(),
                    total_bytes: 0,
                    next_offset: None,
                    unavailable: Some(error.to_string()),
                })
            }
        }
    }
}

pub(super) fn text_page(
    engine: &WorkEngine,
    pin: &RecordPin,
    offset: u64,
    limit: usize,
) -> WorkResult<PayloadPage> {
    if limit == 0 || limit > 64 * 1024 {
        return Err(WorkError::Invalid("invalid text page size"));
    }
    let context = engine
        .context
        .context(engine.access.clone())
        .map_err(WorkError::SourceUnavailable)?;
    let mut page = match pin.record.kind {
        RecordKind::Object | RecordKind::Relation => {
            // MMDB bounds and verifies structured records before decoding them.
            let record = context.read(pin).map_err(WorkError::SourceUnavailable)?;
            let properties = match record.body {
                RecordBody::Object(properties) | RecordBody::Relation(properties) => properties,
                _ => unreachable!(),
            };
            let text = properties
                .get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or(WorkError::Invalid("record has no text property"))?;
            let start = usize::try_from(offset).map_err(|_| WorkError::LimitExceeded)?;
            if start > text.len() || !text.is_char_boundary(start) {
                return Err(WorkError::Invalid("invalid text offset"));
            }
            let end = start.saturating_add(limit).min(text.len());
            PayloadPage {
                bytes: text.as_bytes()[start..end].to_vec(),
                total_bytes: text.len() as u64,
                next_offset: (end < text.len()).then_some(end as u64),
            }
        }
        RecordKind::History => context
            .read_payload(pin, offset, limit)
            .map_err(WorkError::SourceUnavailable)?,
        _ => return Err(WorkError::Invalid("record is not work text")),
    };
    if let Err(error) = std::str::from_utf8(&page.bytes) {
        if error.error_len().is_some() {
            return Err(WorkError::Invalid("work text is not UTF-8"));
        }
        page.bytes.truncate(error.valid_up_to());
        page.next_offset = Some(offset + page.bytes.len() as u64);
    }
    Ok(page)
}
