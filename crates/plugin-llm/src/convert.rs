//! Type conversions between miumiu's internal `ChatRequest` shape and
//! `rig::completion::CompletionRequest`.
//!
//! This is the only translation code that stays in the LLM module after the
//! rig migration. All provider HTTP/SSE/tool-arg-accumulation work moves into
//! the upstream rig crate.
//!
//! Wire direction: miumiu → rig (`chat_message_to_rig`, `chat_request_to_rig`),
//! plus rig → miumiu (`rig_messages_to_chat`) at the persistence boundary.

use anyhow::{bail, Result};
use base64::Engine;
use rig_core::completion::{
    AssistantContent as RigAssistantContent, CompletionRequest as RigCompletionRequest,
    Message as RigMessage, ToolDefinition as RigToolDefinition,
};
use rig_core::message::{
    DocumentSourceKind, Image as RigImage, ImageMediaType, Text as RigText,
    ToolResult as RigToolResult, ToolResultContent, UserContent,
};
use rig_core::OneOrMany;

use miumiu_contracts::llm::AgentTool;
use miumiu_contracts::llm::{ChatContentPart, ChatMessage, ChatRequest, ImageSource};

/// Build a rig `CompletionRequest` from our `ChatRequest`. The model id is set
/// by the caller (each provider knows which route applies); this function only
/// translates messages, tools, and per-request knobs.
pub fn chat_request_to_rig(
    req: &ChatRequest,
    model: impl Into<String>,
) -> Result<RigCompletionRequest> {
    let mut history: Vec<RigMessage> = Vec::with_capacity(req.messages.len() + 1);

    // If a system prompt was passed alongside the messages (legacy callers),
    // prepend it. Callers that already embed the system prompt as the first
    // `ChatMessage::System` entry get a single leading System block either way
    // because rig's `Message::System` is order-preserving.
    if let Some(prompt) = req.system_prompt.as_deref() {
        if !prompt.is_empty() && !leading_message_is_system(&req.messages) {
            history.push(RigMessage::System {
                content: prompt.to_string(),
            });
        }
    }

    for msg in &req.messages {
        history.push(chat_message_to_rig(msg)?);
    }

    let chat_history = OneOrMany::many(history)
        .map_err(|_| anyhow::anyhow!("ChatRequest must contain at least one message"))?;

    let tools = req
        .tools
        .iter()
        .map(agent_tool_to_rig)
        .collect::<Vec<RigToolDefinition>>();

    Ok(RigCompletionRequest {
        model: Some(model.into()),
        preamble: None,
        chat_history,
        documents: Vec::new(),
        tools,
        temperature: req.temperature,
        max_tokens: req.max_tokens.map(u64::from),
        tool_choice: None,
        additional_params: None,
        output_schema: None,
    })
}

fn leading_message_is_system(messages: &[ChatMessage]) -> bool {
    matches!(messages.first(), Some(ChatMessage::System(_)))
}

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
/// text-focused — used at the persistence/display boundary (`Agent::messages`),
/// NOT for the loop's own history (which stays rig-native). Assistant tool-call
/// structure collapses to text here; that is acceptable because the canonical
/// loop history is rig's own `Vec<Message>`.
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

/// True if `msg` is a User message whose leading content is a tool result.
/// Used to avoid trimming history to a point that starts with an orphaned tool
/// result (which providers reject without a preceding assistant tool call).
pub fn is_orphan_tool_result(msg: &RigMessage) -> bool {
    matches!(
        msg,
        RigMessage::User { content }
            if matches!(content.first(), UserContent::ToolResult(_))
    )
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

pub fn agent_tool_to_rig(tool: &AgentTool) -> RigToolDefinition {
    RigToolDefinition {
        name: tool.name.clone(),
        description: tool.description.clone(),
        parameters: tool.parameters_schema.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::llm::TaskType;
    use serde_json::json;

    fn req_with_messages(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            messages,
            task_type: TaskType::Chat,
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            tools: Vec::new(),
            reasoning_effort: None,
        }
    }

    #[test]
    fn user_text_message_round_trips() {
        let req = req_with_messages(vec![ChatMessage::User("hello".into())]);
        let rig = chat_request_to_rig(&req, "model-x").unwrap();
        assert_eq!(rig.model.as_deref(), Some("model-x"));
        assert_eq!(rig.chat_history.len(), 1);
        match rig.chat_history.first() {
            RigMessage::User { content } => match content.first() {
                UserContent::Text(t) => assert_eq!(t.text, "hello"),
                _ => panic!("expected text"),
            },
            _ => panic!("expected user"),
        }
    }

    #[test]
    fn system_then_user_messages_preserve_order() {
        let req = req_with_messages(vec![
            ChatMessage::System("be terse".into()),
            ChatMessage::User("hi".into()),
        ]);
        let rig = chat_request_to_rig(&req, "m").unwrap();
        assert_eq!(rig.chat_history.len(), 2);
        assert!(matches!(
            rig.chat_history.first(),
            RigMessage::System { .. }
        ));
    }

    #[test]
    fn explicit_system_prompt_is_prepended_when_missing() {
        let mut req = req_with_messages(vec![ChatMessage::User("hi".into())]);
        req.system_prompt = Some("be terse".into());
        let rig = chat_request_to_rig(&req, "m").unwrap();
        assert_eq!(rig.chat_history.len(), 2);
        assert!(matches!(
            rig.chat_history.first(),
            RigMessage::System { .. }
        ));
    }

    #[test]
    fn explicit_system_prompt_skipped_when_first_message_is_system() {
        let mut req = req_with_messages(vec![
            ChatMessage::System("custom".into()),
            ChatMessage::User("hi".into()),
        ]);
        req.system_prompt = Some("ignored".into());
        let rig = chat_request_to_rig(&req, "m").unwrap();
        assert_eq!(rig.chat_history.len(), 2);
        match rig.chat_history.first() {
            RigMessage::System { content } => assert_eq!(content, "custom"),
            _ => panic!("expected system"),
        }
    }

    #[test]
    fn tool_message_becomes_user_tool_result() {
        let req = req_with_messages(vec![
            ChatMessage::User("look up X".into()),
            ChatMessage::Tool {
                tool_call_id: "tc_1".into(),
                content: "result body".into(),
            },
        ]);
        let rig = chat_request_to_rig(&req, "m").unwrap();
        let last = rig.chat_history.last();
        match last {
            RigMessage::User { content } => match content.first() {
                UserContent::ToolResult(tr) => {
                    assert_eq!(tr.id, "tc_1");
                    match tr.content.first() {
                        ToolResultContent::Text(t) => assert_eq!(t.text, "result body"),
                        _ => panic!("expected text content"),
                    }
                }
                _ => panic!("expected tool result"),
            },
            _ => panic!("expected user message wrapping tool result"),
        }
    }

    #[test]
    fn assistant_parts_text_blocks_are_concatenated() {
        let req = req_with_messages(vec![ChatMessage::AssistantParts(vec![
            ChatContentPart::Text {
                text: "first ".into(),
            },
            ChatContentPart::Text {
                text: "second".into(),
            },
        ])]);
        let rig = chat_request_to_rig(&req, "m").unwrap();
        match rig.chat_history.first() {
            RigMessage::Assistant { content, .. } => match content.first() {
                RigAssistantContent::Text(t) => assert_eq!(t.text, "first second"),
                _ => panic!("expected text"),
            },
            _ => panic!("expected assistant"),
        }
    }

    #[test]
    fn user_parts_with_image_base64_converts() {
        let req = req_with_messages(vec![ChatMessage::UserParts(vec![
            ChatContentPart::Text {
                text: "describe this".into(),
            },
            ChatContentPart::Image {
                source: ImageSource::Base64 {
                    mime_type: "image/png".into(),
                    data: "aGVsbG8=".into(),
                },
                alt: Some("hi".into()),
            },
        ])]);
        let rig = chat_request_to_rig(&req, "m").unwrap();
        match rig.chat_history.first() {
            RigMessage::User { content } => {
                let items: Vec<_> = content.iter().collect();
                assert_eq!(items.len(), 2);
                assert!(matches!(items[0], UserContent::Text(_)));
                match items[1] {
                    UserContent::Image(img) => {
                        assert!(matches!(img.data, DocumentSourceKind::Base64(_)));
                        assert_eq!(img.media_type, Some(ImageMediaType::PNG));
                    }
                    _ => panic!("expected image"),
                }
            }
            _ => panic!("expected user"),
        }
    }

    #[test]
    fn data_url_image_is_parsed() {
        let req = req_with_messages(vec![ChatMessage::UserParts(vec![ChatContentPart::Image {
            source: ImageSource::DataUrl {
                data_url: "data:image/jpeg;base64,Zm9v".into(),
            },
            alt: None,
        }])]);
        let rig = chat_request_to_rig(&req, "m").unwrap();
        match rig.chat_history.first() {
            RigMessage::User { content } => match content.first() {
                UserContent::Image(img) => {
                    assert_eq!(img.media_type, Some(ImageMediaType::JPEG));
                    match &img.data {
                        DocumentSourceKind::Base64(b) => assert_eq!(b, "Zm9v"),
                        _ => panic!("expected base64"),
                    }
                }
                _ => panic!("expected image"),
            },
            _ => panic!("expected user"),
        }
    }

    #[test]
    fn data_url_without_base64_marker_rejected() {
        let bad = ImageSource::DataUrl {
            data_url: "data:image/png,not-base64".into(),
        };
        assert!(image_source_to_rig(&bad).is_err());
    }

    #[test]
    fn tools_are_translated_with_schema() {
        let mut req = req_with_messages(vec![ChatMessage::User("go".into())]);
        req.tools.push(AgentTool {
            name: "search".into(),
            description: "find things".into(),
            parameters_schema: json!({ "type": "object" }),
        });
        let rig = chat_request_to_rig(&req, "m").unwrap();
        assert_eq!(rig.tools.len(), 1);
        assert_eq!(rig.tools[0].name, "search");
        assert_eq!(rig.tools[0].parameters, json!({ "type": "object" }));
    }

    #[test]
    fn temperature_and_max_tokens_are_passed_through() {
        let mut req = req_with_messages(vec![ChatMessage::User("hi".into())]);
        req.temperature = Some(0.42);
        req.max_tokens = Some(2048);
        let rig = chat_request_to_rig(&req, "m").unwrap();
        assert_eq!(rig.temperature, Some(0.42));
        assert_eq!(rig.max_tokens, Some(2048));
    }

    #[test]
    fn empty_messages_rejected() {
        let req = req_with_messages(Vec::new());
        assert!(chat_request_to_rig(&req, "m").is_err());
    }
}
