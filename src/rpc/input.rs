//! Session input is immutable. Never defer a file read to model dispatch
//! and never accept a blob handle as authority to attach existing bytes.
use super::{invalid, wire, RpcError};
use miumiu_core::{
    decide::{Submission, WhenBusy},
    entry::{Author, Part},
    session::{BlobRef, ReceiptId},
};
use std::{collections::BTreeMap, path::Path};

pub(super) struct Upload {
    pub input: Submission,
    pub media: BTreeMap<BlobRef, Vec<u8>>,
}

pub(super) fn normalize(request: wire::rpc::Input) -> Result<Upload, RpcError> {
    let mut media = BTreeMap::new();
    let mut parts = Vec::new();
    let mut text_bytes = 0;
    let mut media_bytes = 0;
    if request.parts.len() > 64 {
        return Err(RpcError::InvalidInput("too many input parts".into()));
    }
    for part in request.parts {
        let part = match part {
            wire::rpc::InputPart::Text(text) => Part::Text(text),
            wire::rpc::InputPart::File { name, path } => file_reference(&name, &path)?,
            wire::rpc::InputPart::Image(bytes) => {
                media_bytes += bytes.len();
                if media_bytes > wire::rpc::MAX_MEDIA_BYTES {
                    return Err(RpcError::InvalidInput(
                        "images exceed RPC media limit".into(),
                    ));
                }
                let mime = infer::get(&bytes)
                    .map(|kind| kind.mime_type())
                    .filter(|mime| {
                        matches!(
                            *mime,
                            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                        )
                    })
                    .ok_or_else(|| RpcError::InvalidInput("unsupported image".into()))?;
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
        return Err(RpcError::InvalidInput("input text exceeds 64 KiB".into()));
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
fn file_reference(name: &str, path: &str) -> Result<Part, RpcError> {
    let target = Path::new(path).canonicalize().map_err(invalid)?;
    if !target.is_file() || name.contains(['/', '\n', '\r']) {
        return Err(RpcError::InvalidInput("invalid file attachment".into()));
    }
    Ok(Part::Text(format!(
        "[Attached file: {name} ({})]",
        target.display()
    )))
}
