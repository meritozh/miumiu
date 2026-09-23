//! Rig <-> contracts message conversion at the context boundary.
//!
//! These were moved from `src/llm/providers/convert.rs` so plugin-context can
//! rebuild rig messages from durable history and translate the restored window
//! back to contracts `ChatMessage`s without depending on the root crate. The
//! root convert module re-exports the public surface for its own callers.

use anyhow::{bail, Result};
use base64::Engine;
use rig_core::completion::{AssistantContent as RigAssistantContent, Message as RigMessage};
use rig_core::message::{
    DocumentSourceKind, Image as RigImage, ImageMediaType, Text as RigText,
    ToolResult as RigToolResult, ToolResultContent, UserContent,
};
use rig_core::OneOrMany;

use miumiu_contracts::llm::{ChatContentPart, ChatMessage, ImageSource};

pub fn chat_message_to_rig(msg: &ChatMessage) -> Result<RigMessage> {
    Ok(match msg {
        ChatMessage::System(text) => RigMessage::System {
            content: text.clone(),
        },
        ChatMessage::User(text) => RigMessage::User {
            content: OneOrMany::one(UserContent::Text(RigText { text: text.clone() })),
        },
        ChatMessage::UserParts(parts) => {
            let user_parts = parts
                .iter()
                .map(content_part_to_user_content)
                .collect::<Result<Vec<UserContent>>>()?;
            let content = OneOrMany::many(user_parts).map_err(|_| {
                anyhow::anyhow!("UserParts must contain at least one content block")
            })?;
            RigMessage::User { content }
        }
        ChatMessage::Assistant(text) => RigMessage::Assistant {
            id: None,
            content: OneOrMany::one(RigAssistantContent::Text(RigText { text: text.clone() })),
        },
        ChatMessage::AssistantParts(parts) => {
            // Today the agent loop only emits assistant text (tool calls live
            // in a separate channel and re-enter via Tool messages). Anything
            // beyond Text is folded into Text for now to preserve content.
            let mut buf = String::new();
            for part in parts {
                if let ChatContentPart::Text { text } = part {
                    buf.push_str(text);
                }
            }
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(RigAssistantContent::Text(RigText { text: buf })),
            }
        }
        ChatMessage::Tool {
            tool_call_id,
            content,
        } => RigMessage::User {
            content: OneOrMany::one(UserContent::ToolResult(RigToolResult {
                id: tool_call_id.clone(),
                call_id: None,
                content: OneOrMany::one(ToolResultContent::Text(RigText {
                    text: content.clone(),
                })),
            })),
        },
        ChatMessage::ToolParts {
            tool_call_id,
            content,
        } => {
            let blocks = content
                .iter()
                .map(content_part_to_tool_result_content)
                .collect::<Result<Vec<ToolResultContent>>>()?;
            let content = OneOrMany::many(blocks).map_err(|_| {
                anyhow::anyhow!("ToolParts must contain at least one content block")
            })?;
            RigMessage::User {
                content: OneOrMany::one(UserContent::ToolResult(RigToolResult {
                    id: tool_call_id.clone(),
                    call_id: None,
                    content,
                })),
            }
        }
    })
}

pub fn content_part_to_user_content(part: &ChatContentPart) -> Result<UserContent> {
    Ok(match part {
        ChatContentPart::Text { text } => UserContent::Text(RigText { text: text.clone() }),
        ChatContentPart::Image { source, .. } => UserContent::Image(image_source_to_rig(source)?),
        ChatContentPart::ToolResult {
            tool_call_id,
            content,
            is_error: _is_error,
        } => UserContent::ToolResult(RigToolResult {
            id: tool_call_id.clone(),
            call_id: None,
            content: OneOrMany::one(ToolResultContent::Text(RigText {
                text: content.clone(),
            })),
        }),
    })
}

/// Reverse direction: rig `Message`s → our `ChatMessage`s. Best-effort and
/// text-focused — used at the persistence/display boundary. Assistant tool-call
/// structure collapses to text here; the canonical loop history stays rig-native.
pub fn rig_messages_to_chat(messages: &[RigMessage]) -> Vec<ChatMessage> {
    let mut out = Vec::new();
    for message in messages {
        match message {
            RigMessage::System { content } => out.push(ChatMessage::System(content.clone())),
            RigMessage::User { content } => {
                // Emit any leading text as one User message, then tool results,
                // preserving relative order (text-before-tool, not inverted).
                let mut text_parts = Vec::new();
                let flush_text = |parts: &mut Vec<String>, out: &mut Vec<ChatMessage>| {
                    if !parts.is_empty() {
                        out.push(ChatMessage::User(std::mem::take(parts).join("\n")));
                    }
                };
                for item in content.iter() {
                    match item {
                        UserContent::Text(t) => text_parts.push(t.text.clone()),
                        UserContent::ToolResult(tr) => {
                            flush_text(&mut text_parts, &mut out);
                            out.push(ChatMessage::Tool {
                                tool_call_id: tr.id.clone(),
                                content: tool_result_content_text(&tr.content),
                            });
                        }
                        // Multimodal user parts are summarized as placeholders
                        // for storage.
                        UserContent::Image(_) => text_parts.push("[image]".to_string()),
                        UserContent::Audio(_) => text_parts.push("[audio]".to_string()),
                        UserContent::Video(_) => text_parts.push("[video]".to_string()),
                        UserContent::Document(_) => text_parts.push("[document]".to_string()),
                    }
                }
                flush_text(&mut text_parts, &mut out);
            }
            RigMessage::Assistant { content, .. } => {
                let mut text = String::new();
                for item in content.iter() {
                    match item {
                        RigAssistantContent::Text(t) => text.push_str(&t.text),
                        RigAssistantContent::ToolCall(tc) => {
                            // Note the call inline for persistence/display.
                            text.push_str(&format!(
                                "\n[tool call: {}({})]",
                                tc.function.name, tc.function.arguments
                            ));
                        }
                        RigAssistantContent::Reasoning(_) | RigAssistantContent::Image(_) => {}
                    }
                }
                out.push(ChatMessage::Assistant(text));
            }
        }
    }
    out
}

fn tool_result_content_text(content: &OneOrMany<ToolResultContent>) -> String {
    content
        .iter()
        .filter_map(|item| match item {
            ToolResultContent::Text(t) => Some(t.text.clone()),
            ToolResultContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn content_part_to_tool_result_content(part: &ChatContentPart) -> Result<ToolResultContent> {
    Ok(match part {
        ChatContentPart::Text { text } => ToolResultContent::Text(RigText { text: text.clone() }),
        ChatContentPart::Image { source, .. } => {
            ToolResultContent::Image(image_source_to_rig(source)?)
        }
        ChatContentPart::ToolResult { content, .. } => ToolResultContent::Text(RigText {
            text: content.clone(),
        }),
    })
}

pub fn image_source_to_rig(source: &ImageSource) -> Result<RigImage> {
    match source {
        ImageSource::LocalPath { path } => {
            let bytes = std::fs::read(path)
                .map_err(|e| anyhow::anyhow!("failed to read image at {path}: {e}"))?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let media_type = media_type_from_extension(path);
            Ok(RigImage {
                data: DocumentSourceKind::Base64(b64),
                media_type,
                detail: None,
                additional_params: None,
            })
        }
        ImageSource::DataUrl { data_url } => {
            let (mime, b64) = parse_data_url(data_url)?;
            Ok(RigImage {
                data: DocumentSourceKind::Base64(b64),
                media_type: media_type_from_mime(&mime),
                detail: None,
                additional_params: None,
            })
        }
        ImageSource::Base64 { mime_type, data } => Ok(RigImage {
            data: DocumentSourceKind::Base64(data.clone()),
            media_type: media_type_from_mime(mime_type),
            detail: None,
            additional_params: None,
        }),
    }
}

fn parse_data_url(data_url: &str) -> Result<(String, String)> {
    // data:image/png;base64,XXXX
    let rest = data_url
        .strip_prefix("data:")
        .ok_or_else(|| anyhow::anyhow!("data URL missing `data:` prefix"))?;
    let (header, payload) = rest
        .split_once(',')
        .ok_or_else(|| anyhow::anyhow!("data URL missing payload"))?;
    let mime = header
        .split(';')
        .next()
        .unwrap_or("application/octet-stream")
        .to_string();
    if !header.contains("base64") {
        bail!("data URL is not base64-encoded; only base64 payloads are supported");
    }
    Ok((mime, payload.to_string()))
}

fn media_type_from_extension(path: &str) -> Option<ImageMediaType> {
    let lower = path.rsplit('.').next().map(str::to_ascii_lowercase)?;
    Some(match lower.as_str() {
        "jpg" | "jpeg" => ImageMediaType::JPEG,
        "png" => ImageMediaType::PNG,
        "gif" => ImageMediaType::GIF,
        "webp" => ImageMediaType::WEBP,
        "heic" => ImageMediaType::HEIC,
        "heif" => ImageMediaType::HEIF,
        "svg" => ImageMediaType::SVG,
        _ => return None,
    })
}

fn media_type_from_mime(mime: &str) -> Option<ImageMediaType> {
    let trimmed = mime.trim().to_ascii_lowercase();
    Some(match trimmed.as_str() {
        "image/jpeg" | "image/jpg" | "jpeg" | "jpg" => ImageMediaType::JPEG,
        "image/png" | "png" => ImageMediaType::PNG,
        "image/gif" | "gif" => ImageMediaType::GIF,
        "image/webp" | "webp" => ImageMediaType::WEBP,
        "image/heic" | "heic" => ImageMediaType::HEIC,
        "image/heif" | "heif" => ImageMediaType::HEIF,
        "image/svg+xml" | "image/svg" | "svg" => ImageMediaType::SVG,
        _ => return None,
    })
}
