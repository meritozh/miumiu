//! Session input is immutable. Never defer a file read to model dispatch
//! and never accept a blob handle as authority to attach existing bytes.
use super::{invalid, wire, ApiError};
use base64::{engine::general_purpose::STANDARD, Engine};
use miumiu_core::{
    decide::{Submission, WhenBusy},
    entry::{Author, Part},
    session::{BlobRef, ReceiptId},
};
use std::{collections::BTreeMap, path::Path};

const MAX_MEDIA: usize = 32 * 1024 * 1024;
pub(super) const BODY_LIMIT: usize = MAX_MEDIA * 4 / 3 + 128 * 1024;

pub(super) struct Upload {
    pub input: Submission,
    pub media: BTreeMap<BlobRef, Vec<u8>>,
}

pub(super) fn normalize(request: wire::Input) -> Result<Upload, ApiError> {
    let mut media = BTreeMap::new();
    let mut parts = Vec::new();
    let mut text_bytes = 0;
    let mut media_bytes = 0;
    if request.parts.len() > 64 {
        return Err(ApiError::bad_request("too many input parts"));
    }
    for part in request.parts {
        let part = match part {
            wire::InputPart::Text { text } => Part::Text(text),
            wire::InputPart::File { name, path } => file_reference(&name, &path)?,
            wire::InputPart::Image { base64 } => {
                let bytes = STANDARD.decode(base64).map_err(invalid)?;
                media_bytes += bytes.len();
                if media_bytes > MAX_MEDIA {
                    return Err(ApiError::bad_request("images exceed 32 MiB"));
                }
                let mime = infer::get(&bytes)
                    .map(|kind| kind.mime_type())
                    .filter(|mime| {
                        matches!(
                            *mime,
                            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                        )
                    })
                    .ok_or_else(|| ApiError::bad_request("unsupported image"))?;
                let blob = BlobRef::of(&bytes);
                media.insert(blob, bytes);
                Part::Media {
                    mime: mime.into(),
                    blob,
                }
            }
        };
        if let Part::Text(text) = &part {
            text_bytes += text.len();
        }
        parts.push(part);
    }
    if text_bytes > 64 * 1024 {
        return Err(ApiError::bad_request("input text exceeds 64 KiB"));
    }
    let when_busy = match request.when_busy {
        wire::WhenBusy::Queue => WhenBusy::Queue,
        wire::WhenBusy::Steer => WhenBusy::Steer,
        wire::WhenBusy::Reject => WhenBusy::Reject,
    };
    Ok(Upload {
        input: Submission {
            receipt: ReceiptId(request.receipt_id),
            author: Author::Owner,
            parts,
            reply_to: request.reply_to,
            self_contained: request.self_contained,
            when_busy,
            budget: Default::default(),
        },
        media,
    })
}

/// Non-image attachments retain the existing textual reference semantics.
/// This names a path, never grants read access to it.
fn file_reference(name: &str, path: &str) -> Result<Part, ApiError> {
    let target = Path::new(path).canonicalize().map_err(invalid)?;
    if !target.is_file() || name.contains(['/', '\n', '\r']) {
        return Err(ApiError::bad_request("invalid file attachment"));
    }
    Ok(Part::Text(format!(
        "[Attached file: {name} ({})]",
        target.display()
    )))
}
