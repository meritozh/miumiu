//! Type conversions between miumiu's internal `ChatRequest` shape and
//! `rig::completion::CompletionRequest`.
//!
//! The message/content conversions were moved to the `plugin-context` crate
//! (Phase 2c). Re-exported here so existing
//! `crate::llm::providers::convert::*` paths keep working. This file keeps the
//! ChatRequest -> rig CompletionRequest bridge and the orphan-tool-result helper.

use anyhow::Result;
use rig_core::completion::{
    CompletionRequest as RigCompletionRequest, Message as RigMessage,
    ToolDefinition as RigToolDefinition,
};
use rig_core::message::UserContent;
use rig_core::OneOrMany;

use miumiu_contracts::llm::{AgentTool, ChatMessage, ChatRequest};

// Re-exported from plugin-context so root callers keep their existing paths.
pub use plugin_context::convert::{
    chat_message_to_rig, content_part_to_user_content, image_source_to_rig, rig_messages_to_chat,
};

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

pub fn is_orphan_tool_result(msg: &RigMessage) -> bool {
    matches!(
        msg,
        RigMessage::User { content }
            if matches!(content.first(), UserContent::ToolResult(_))
    )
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
    use miumiu_contracts::llm::{ChatContentPart, ImageSource, TaskType};
    use rig_core::completion::AssistantContent as RigAssistantContent;
    use rig_core::message::{DocumentSourceKind, ImageMediaType, ToolResultContent};
    use serde_json::json;

    fn req_with_messages(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            messages,
            task_type: TaskType::Chat,
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            tools: Vec::new(),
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
