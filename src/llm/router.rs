use crate::llm::config::{resolve_api_key, resolve_route, ResolvedRoute};
use crate::llm::types::{
    AssistantMessage, ChatContentPart, ChatMessage, ChatRequest, ImageSource, LlmConfig,
    StopReason, StreamChunk, ToolCall,
};
use async_trait::async_trait;
use base64::Engine;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

// ── OpenAI streaming tool-call accumulator ───────────────────────────

#[derive(Default)]
struct OpenAiToolCallAcc {
    id: String,
    name: String,
    args: String,
}

fn accumulate_openai_delta(
    accumulators: &mut std::collections::HashMap<u32, OpenAiToolCallAcc>,
    deltas: &[async_openai::types::ChatCompletionMessageToolCallChunk],
) {
    for delta in deltas {
        let entry = accumulators.entry(delta.index).or_default();
        if let Some(id) = &delta.id {
            entry.id = id.clone();
        }
        if let Some(function) = &delta.function {
            if let Some(name) = &function.name {
                entry.name = name.clone();
            }
            if let Some(args) = &function.arguments {
                entry.args.push_str(args);
            }
        }
    }
}

fn finalize_openai_tool_calls(
    accumulators: std::collections::HashMap<u32, OpenAiToolCallAcc>,
) -> Vec<ToolCall> {
    let mut indexed: Vec<(u32, OpenAiToolCallAcc)> = accumulators.into_iter().collect();
    indexed.sort_by_key(|(k, _)| *k);
    indexed
        .into_iter()
        .map(|(_, acc)| {
            let arguments = match serde_json::from_str::<serde_json::Value>(&acc.args) {
                Ok(v) => v,
                Err(e) => serde_json::json!({
                    "__tool_arg_parse_error": e.to_string(),
                    "__raw_arguments": acc.args,
                }),
            };
            ToolCall {
                id: acc.id,
                name: acc.name,
                arguments,
            }
        })
        .collect()
}

// ── Anthropic streaming tool-call accumulator ───────────────────────

#[derive(Default)]
struct AnthropicToolCallAccumulator {
    id: String,
    name: String,
    args: String,
}

fn finalize_anthropic_tool_calls(
    accumulators: std::collections::HashMap<usize, AnthropicToolCallAccumulator>,
) -> Vec<ToolCall> {
    let mut indexed: Vec<(usize, AnthropicToolCallAccumulator)> =
        accumulators.into_iter().collect();
    indexed.sort_by_key(|(k, _)| *k);
    indexed
        .into_iter()
        .map(|(_, acc)| {
            let arguments = if acc.args.is_empty() {
                serde_json::json!({})
            } else {
                match serde_json::from_str::<serde_json::Value>(&acc.args) {
                    Ok(v) => v,
                    Err(e) => serde_json::json!({
                        "__tool_arg_parse_error": e.to_string(),
                        "__raw_arguments": acc.args,
                    }),
                }
            };
            ToolCall {
                id: acc.id,
                name: acc.name,
                arguments,
            }
        })
        .collect()
}

// ── LlmRouter ────────────────────────────────────────────────────────

pub struct LlmRouter {
    config: LlmConfig,
}

#[async_trait]
pub trait LlmRouterTrait: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<StreamChunk>>;
}

impl LlmRouter {
    pub fn new(config: &LlmConfig) -> anyhow::Result<Self> {
        Ok(Self {
            config: config.clone(),
        })
    }
}

#[async_trait]
impl LlmRouterTrait for LlmRouter {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage> {
        let resolved = resolve_route(&self.config, request.task_type)?;
        let api_key = resolve_api_key(&resolved.provider_config, &resolved.route.provider);

        match resolved.route.provider.as_str() {
            "anthropic" => {
                self.chat_anthropic(request, api_key.expose(), &resolved)
                    .await
            }
            _ => self.chat_openai(request, api_key.expose(), &resolved).await,
        }
    }

    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<StreamChunk>> {
        let resolved = resolve_route(&self.config, request.task_type)?;
        let api_key = resolve_api_key(&resolved.provider_config, &resolved.route.provider);

        match resolved.route.provider.as_str() {
            "anthropic" => {
                self.stream_anthropic(request, api_key.expose(), &resolved)
                    .await
            }
            _ => {
                self.stream_openai(request, api_key.expose(), &resolved)
                    .await
            }
        }
    }
}

// ── OpenAI-compatible provider ───────────────────────────────────────

impl LlmRouter {
    async fn chat_openai(
        &self,
        request: ChatRequest,
        api_key: &str,
        resolved: &ResolvedRoute,
    ) -> anyhow::Result<AssistantMessage> {
        use async_openai::config::OpenAIConfig;
        use async_openai::types::CreateChatCompletionRequestArgs;
        use async_openai::Client;

        let mut config = OpenAIConfig::new().with_api_key(api_key);
        if let Some(ref base_url) = resolved.provider_config.base_url {
            config = config.with_api_base(base_url);
        }
        let client = Client::with_config(config);
        let messages = build_openai_messages(&request.messages, request.system_prompt.as_deref());

        let mut builder = CreateChatCompletionRequestArgs::default();
        builder.model(&resolved.route.model);
        builder.messages(messages);

        let openai_tools = build_openai_tools(&request.tools)?;
        if !openai_tools.is_empty() {
            builder.tools(openai_tools);
        }

        if let Some(max_tokens) = request.max_tokens {
            builder.max_tokens(max_tokens);
        }
        if let Some(temperature) = request.temperature {
            builder.temperature(temperature as f32);
        }

        let response = client.chat().create(builder.build()?).await?;

        let choice = response
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No response choices returned"))?;

        let tool_calls = choice
            .message
            .tool_calls
            .unwrap_or_default()
            .into_iter()
            .map(|tc| {
                let arguments =
                    match serde_json::from_str::<serde_json::Value>(&tc.function.arguments) {
                        Ok(v) => v,
                        Err(e) => serde_json::json!({
                            "__tool_arg_parse_error": e.to_string(),
                            "__raw_arguments": tc.function.arguments,
                        }),
                    };
                ToolCall {
                    id: tc.id,
                    name: tc.function.name,
                    arguments,
                }
            })
            .collect();

        Ok(AssistantMessage {
            content: choice.message.content,
            tool_calls,
            stop_reason: choice
                .finish_reason
                .map(StopReason::from_openai)
                .unwrap_or(StopReason::Unknown),
        })
    }

    async fn stream_openai(
        &self,
        request: ChatRequest,
        api_key: &str,
        resolved: &ResolvedRoute,
    ) -> anyhow::Result<ReceiverStream<StreamChunk>> {
        use async_openai::config::OpenAIConfig;
        use async_openai::types::CreateChatCompletionRequestArgs;
        use async_openai::Client;

        let mut config = OpenAIConfig::new().with_api_key(api_key);
        if let Some(ref base_url) = resolved.provider_config.base_url {
            config = config.with_api_base(base_url);
        }
        let client = Client::with_config(config);
        let messages = build_openai_messages(&request.messages, request.system_prompt.as_deref());

        let mut builder = CreateChatCompletionRequestArgs::default();
        builder.model(&resolved.route.model);
        builder.messages(messages);

        let openai_tools = build_openai_tools(&request.tools)?;
        if !openai_tools.is_empty() {
            builder.tools(openai_tools);
        }

        if let Some(max_tokens) = request.max_tokens {
            builder.max_tokens(max_tokens);
        }
        if let Some(temperature) = request.temperature {
            builder.temperature(temperature as f32);
        }

        let stream = client.chat().create_stream(builder.build()?).await?;
        let (tx, rx) = mpsc::channel(256);

        tokio::spawn(async move {
            use std::collections::HashMap;
            let mut stream = std::pin::pin!(stream);
            let mut accumulators: HashMap<u32, OpenAiToolCallAcc> = HashMap::new();
            let mut stop_reason: Option<StopReason> = None;
            while let Some(result) = stream.next().await {
                match result {
                    Ok(chunk) => {
                        for choice in chunk.choices {
                            if let Some(content) = choice.delta.content {
                                if tx.send(StreamChunk::TextDelta(content)).await.is_err() {
                                    return;
                                }
                            }
                            if let Some(tool_call_chunks) = choice.delta.tool_calls {
                                accumulate_openai_delta(&mut accumulators, &tool_call_chunks);
                            }
                            if let Some(reason) = choice.finish_reason {
                                stop_reason = Some(StopReason::from_openai(reason));
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(StreamChunk::Error(e.to_string())).await;
                        return;
                    }
                }
            }
            let tool_calls = finalize_openai_tool_calls(accumulators);
            let _ = tx
                .send(StreamChunk::Completed {
                    tool_calls,
                    stop_reason: stop_reason.unwrap_or(StopReason::Unknown),
                })
                .await;
        });

        Ok(ReceiverStream::new(rx))
    }
}

// ── Anthropic provider ───────────────────────────────────────────────

impl LlmRouter {
    async fn chat_anthropic(
        &self,
        request: ChatRequest,
        api_key: &str,
        resolved: &ResolvedRoute,
    ) -> anyhow::Result<AssistantMessage> {
        use async_anthropic::types::{CreateMessagesRequestBuilder, MessageContent};
        use async_anthropic::Client;

        let client = Client::from_api_key(api_key);
        let (system, messages) =
            build_anthropic_messages(&request.messages, request.system_prompt.as_deref());

        let mut builder = CreateMessagesRequestBuilder::default();
        builder.model(resolved.route.model.clone());
        builder.messages(messages);
        builder.max_tokens(request.max_tokens.unwrap_or(2048) as i32);

        let anthropic_tools = build_anthropic_tools(&request.tools)?;
        if !anthropic_tools.is_empty() {
            builder.tools(anthropic_tools);
        }

        if let Some(sys) = system {
            builder.system(sys);
        }
        if let Some(temperature) = request.temperature {
            builder.temperature(temperature as f32);
        }

        let response = client.messages().create(builder.build()?).await?;

        let text = response.content.as_ref().and_then(|blocks| {
            blocks.iter().find_map(|b| match b {
                MessageContent::Text(t) => Some(t.text.clone()),
                _ => None,
            })
        });

        let tool_calls = response
            .content
            .unwrap_or_default()
            .into_iter()
            .filter_map(|b| match b {
                MessageContent::ToolUse(tu) => Some(ToolCall {
                    id: tu.id,
                    name: tu.name,
                    arguments: tu.input,
                }),
                _ => None,
            })
            .collect();

        Ok(AssistantMessage {
            content: text,
            tool_calls,
            stop_reason: response
                .stop_reason
                .as_deref()
                .map(StopReason::from_anthropic)
                .unwrap_or(StopReason::Unknown),
        })
    }

    async fn stream_anthropic(
        &self,
        request: ChatRequest,
        api_key: &str,
        resolved: &ResolvedRoute,
    ) -> anyhow::Result<ReceiverStream<StreamChunk>> {
        use async_anthropic::types::CreateMessagesRequestBuilder;
        use async_anthropic::Client;

        let client = Client::from_api_key(api_key);
        let (system, messages) =
            build_anthropic_messages(&request.messages, request.system_prompt.as_deref());

        let mut builder = CreateMessagesRequestBuilder::default();
        builder.model(resolved.route.model.clone());
        builder.messages(messages);
        builder.max_tokens(request.max_tokens.unwrap_or(2048) as i32);

        let anthropic_tools = build_anthropic_tools(&request.tools)?;
        if !anthropic_tools.is_empty() {
            builder.tools(anthropic_tools);
        }

        if let Some(sys) = system {
            builder.system(sys);
        }
        if let Some(temperature) = request.temperature {
            builder.temperature(temperature as f32);
        }

        let stream = client.messages().create_stream(builder.build()?).await;
        let (tx, rx) = mpsc::channel(256);

        tokio::spawn(async move {
            use async_anthropic::types::{ContentBlockDelta, MessageContent, MessagesStreamEvent};
            use std::collections::HashMap;

            let mut stream = std::pin::pin!(stream);
            let mut accumulators: HashMap<usize, AnthropicToolCallAccumulator> = HashMap::new();
            let mut stop_reason: Option<StopReason> = None;

            while let Some(result) = stream.next().await {
                match result {
                    Ok(event) => match event {
                        MessagesStreamEvent::ContentBlockStart {
                            index,
                            content_block,
                        } => {
                            if let MessageContent::ToolUse(tu) = content_block {
                                accumulators.insert(
                                    index,
                                    AnthropicToolCallAccumulator {
                                        id: tu.id,
                                        name: tu.name,
                                        // args will remain empty — the library (async-anthropic
                                        // 0.4.0) only exposes ContentBlockDelta::TextDelta;
                                        // InputJsonDelta is not yet modeled, so no delta
                                        // accumulation is possible. finalize_anthropic_tool_calls
                                        // maps empty args → serde_json::json!({}).
                                        args: String::new(),
                                    },
                                );
                            }
                        }
                        MessagesStreamEvent::ContentBlockDelta { delta, .. } => match delta {
                            ContentBlockDelta::TextDelta { text } => {
                                if tx.send(StreamChunk::TextDelta(text)).await.is_err() {
                                    return;
                                }
                            }
                        },
                        MessagesStreamEvent::MessageDelta { delta, .. } => {
                            if let Some(reason) = delta.stop_reason {
                                stop_reason = Some(StopReason::from_anthropic(&reason));
                            }
                        }
                        _ => {}
                    },
                    Err(e) => {
                        let _ = tx.send(StreamChunk::Error(e.to_string())).await;
                        return;
                    }
                }
            }

            let tool_calls = finalize_anthropic_tool_calls(accumulators);
            let _ = tx
                .send(StreamChunk::Completed {
                    tool_calls,
                    stop_reason: stop_reason.unwrap_or(StopReason::Unknown),
                })
                .await;
        });

        Ok(ReceiverStream::new(rx))
    }
}

// ── Tool conversion helpers ──────────────────────────────────────────

fn build_openai_tools(
    tools: &[crate::agent::types::AgentTool],
) -> anyhow::Result<Vec<async_openai::types::ChatCompletionTool>> {
    use async_openai::types::{ChatCompletionToolArgs, ChatCompletionToolType, FunctionObjectArgs};

    tools
        .iter()
        .map(|t| {
            let function = FunctionObjectArgs::default()
                .name(t.name.clone())
                .description(t.description.clone())
                .parameters(t.parameters_schema.clone())
                .build()?;
            let tool = ChatCompletionToolArgs::default()
                .r#type(ChatCompletionToolType::Function)
                .function(function)
                .build()?;
            Ok(tool)
        })
        .collect()
}

fn build_anthropic_tools(
    tools: &[crate::agent::types::AgentTool],
) -> anyhow::Result<Vec<serde_json::Map<String, serde_json::Value>>> {
    tools
        .iter()
        .map(|t| {
            let mut map = serde_json::Map::new();
            map.insert("name".into(), serde_json::Value::String(t.name.clone()));
            map.insert(
                "description".into(),
                serde_json::Value::String(t.description.clone()),
            );
            map.insert("input_schema".into(), t.parameters_schema.clone());
            Ok(map)
        })
        .collect()
}

// ── Message conversion helpers ───────────────────────────────────────

fn build_openai_messages(
    messages: &[ChatMessage],
    system_prompt: Option<&str>,
) -> Vec<async_openai::types::ChatCompletionRequestMessage> {
    use async_openai::types::{
        ChatCompletionRequestAssistantMessage, ChatCompletionRequestAssistantMessageContent,
        ChatCompletionRequestSystemMessage, ChatCompletionRequestToolMessage,
        ChatCompletionRequestToolMessageContent, ChatCompletionRequestUserMessage,
        ChatCompletionRequestUserMessageContent,
    };

    let mut out: Vec<async_openai::types::ChatCompletionRequestMessage> = Vec::new();

    if let Some(prompt) = system_prompt {
        out.push(ChatCompletionRequestSystemMessage::from(prompt).into());
    }

    for msg in messages {
        match msg {
            ChatMessage::System(s) => {
                out.push(ChatCompletionRequestSystemMessage::from(s.as_str()).into());
            }
            ChatMessage::User(s) => {
                out.push(ChatCompletionRequestUserMessage::from(s.as_str()).into());
            }
            ChatMessage::UserParts(parts) => {
                out.push(
                    ChatCompletionRequestUserMessage {
                        content: ChatCompletionRequestUserMessageContent::Array(
                            build_openai_user_parts(parts),
                        ),
                        name: None,
                    }
                    .into(),
                );
            }
            ChatMessage::Assistant(s) => {
                out.push(ChatCompletionRequestAssistantMessage::from(s.as_str()).into());
            }
            ChatMessage::AssistantParts(parts) => {
                out.push(
                    ChatCompletionRequestAssistantMessage {
                        content: Some(ChatCompletionRequestAssistantMessageContent::Text(
                            ChatMessage::AssistantParts(parts.clone()).text_for_storage(),
                        )),
                        refusal: None,
                        name: None,
                        audio: None,
                        tool_calls: None,
                        #[allow(deprecated)]
                        function_call: None,
                    }
                    .into(),
                );
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => {
                out.push(
                    ChatCompletionRequestToolMessage {
                        content: ChatCompletionRequestToolMessageContent::Text(content.clone()),
                        tool_call_id: tool_call_id.clone(),
                    }
                    .into(),
                );
            }
            ChatMessage::ToolParts {
                tool_call_id,
                content,
            } => {
                out.push(
                    ChatCompletionRequestToolMessage {
                        content: ChatCompletionRequestToolMessageContent::Text(
                            ChatMessage::ToolParts {
                                tool_call_id: tool_call_id.clone(),
                                content: content.clone(),
                            }
                            .text_for_storage(),
                        ),
                        tool_call_id: tool_call_id.clone(),
                    }
                    .into(),
                );
            }
        }
    }

    out
}

fn build_openai_user_parts(
    parts: &[ChatContentPart],
) -> Vec<async_openai::types::ChatCompletionRequestUserMessageContentPart> {
    use async_openai::types::{
        ChatCompletionRequestMessageContentPartImage, ChatCompletionRequestMessageContentPartText,
        ChatCompletionRequestUserMessageContentPart, ImageUrl,
    };

    let mut out = Vec::new();
    for part in parts {
        match part {
            ChatContentPart::Text { text } => {
                out.push(ChatCompletionRequestUserMessageContentPart::Text(
                    ChatCompletionRequestMessageContentPartText { text: text.clone() },
                ));
            }
            ChatContentPart::Image { source, alt } => match image_source_to_url(source) {
                Some(url) => out.push(ChatCompletionRequestUserMessageContentPart::ImageUrl(
                    ChatCompletionRequestMessageContentPartImage {
                        image_url: ImageUrl { url, detail: None },
                    },
                )),
                None => out.push(ChatCompletionRequestUserMessageContentPart::Text(
                    ChatCompletionRequestMessageContentPartText {
                        text: format!(
                            "[image unavailable: {}]",
                            alt.as_deref().unwrap_or("no alt text")
                        ),
                    },
                )),
            },
            ChatContentPart::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => out.push(ChatCompletionRequestUserMessageContentPart::Text(
                ChatCompletionRequestMessageContentPartText {
                    text: if *is_error {
                        format!("[tool result {tool_call_id} error: {content}]")
                    } else {
                        format!("[tool result {tool_call_id}: {content}]")
                    },
                },
            )),
        }
    }
    out
}

fn image_source_to_url(source: &ImageSource) -> Option<String> {
    match source {
        ImageSource::DataUrl { data_url } => Some(data_url.clone()),
        ImageSource::Base64 { mime_type, data } => Some(format!("data:{mime_type};base64,{data}")),
        ImageSource::LocalPath { path } => {
            let bytes = std::fs::read(path).ok()?;
            let mime = mime_for_path(path);
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
            Some(format!("data:{mime};base64,{encoded}"))
        }
    }
}

fn mime_for_path(path: &str) -> &'static str {
    match std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        _ => "image/png",
    }
}

fn build_anthropic_messages(
    messages: &[ChatMessage],
    system_prompt: Option<&str>,
) -> (Option<String>, Vec<async_anthropic::types::Message>) {
    use async_anthropic::types::{
        MessageBuilder, MessageContent, MessageContentList, MessageRole, ToolResultBuilder,
    };

    let mut system = system_prompt.map(|s| s.to_string());
    let mut out = Vec::new();

    for msg in messages {
        match msg {
            ChatMessage::System(s) => {
                if system.is_none() {
                    let _ = system.insert(s.clone());
                }
            }
            ChatMessage::User(s) => {
                out.push(
                    MessageBuilder::default()
                        .role(MessageRole::User)
                        .content(s.as_str())
                        .build()
                        .unwrap(),
                );
            }
            ChatMessage::UserParts(parts) => {
                out.push(
                    MessageBuilder::default()
                        .role(MessageRole::User)
                        .content(ChatMessage::UserParts(parts.clone()).text_for_storage())
                        .build()
                        .unwrap(),
                );
            }
            ChatMessage::Assistant(s) => {
                out.push(
                    MessageBuilder::default()
                        .role(MessageRole::Assistant)
                        .content(s.as_str())
                        .build()
                        .unwrap(),
                );
            }
            ChatMessage::AssistantParts(parts) => {
                out.push(
                    MessageBuilder::default()
                        .role(MessageRole::Assistant)
                        .content(ChatMessage::AssistantParts(parts.clone()).text_for_storage())
                        .build()
                        .unwrap(),
                );
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => {
                let tool_result = ToolResultBuilder::default()
                    .tool_use_id(tool_call_id)
                    .content(content.clone())
                    .build()
                    .unwrap();
                out.push(
                    MessageBuilder::default()
                        .role(MessageRole::User)
                        .content(MessageContentList(vec![MessageContent::ToolResult(
                            tool_result,
                        )]))
                        .build()
                        .unwrap(),
                );
            }
            ChatMessage::ToolParts {
                tool_call_id,
                content,
            } => {
                let tool_result = ToolResultBuilder::default()
                    .tool_use_id(tool_call_id)
                    .content(
                        ChatMessage::ToolParts {
                            tool_call_id: tool_call_id.clone(),
                            content: content.clone(),
                        }
                        .text_for_storage(),
                    )
                    .build()
                    .unwrap();
                out.push(
                    MessageBuilder::default()
                        .role(MessageRole::User)
                        .content(MessageContentList(vec![MessageContent::ToolResult(
                            tool_result,
                        )]))
                        .build()
                        .unwrap(),
                );
            }
        }
    }

    (system, out)
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::types::AgentTool;

    fn sample_tools() -> Vec<AgentTool> {
        vec![AgentTool {
            name: "echo".into(),
            description: "Echoes input".into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
            }),
        }]
    }

    #[test]
    fn build_openai_tools_round_trips_schema() {
        let out = build_openai_tools(&sample_tools()).unwrap();
        assert_eq!(out.len(), 1);
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["type"], "function");
        assert_eq!(json["function"]["name"], "echo");
        assert_eq!(json["function"]["description"], "Echoes input");
        assert_eq!(json["function"]["parameters"]["required"][0], "text");
    }

    #[test]
    fn build_openai_tools_empty_returns_empty() {
        assert!(build_openai_tools(&[]).unwrap().is_empty());
    }

    #[test]
    fn build_anthropic_tools_uses_input_schema_field() {
        let out = build_anthropic_tools(&sample_tools()).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], "echo");
        assert_eq!(out[0]["description"], "Echoes input");
        assert_eq!(out[0]["input_schema"]["required"][0], "text");
    }

    #[test]
    fn build_openai_messages_supports_multimodal_user_parts() {
        let messages = vec![ChatMessage::UserParts(vec![
            ChatContentPart::text("look"),
            ChatContentPart::Image {
                source: ImageSource::DataUrl {
                    data_url: "data:image/png;base64,abc".to_string(),
                },
                alt: Some("sample".to_string()),
            },
        ])];
        let out = build_openai_messages(&messages, None);
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["role"], "user");
        assert_eq!(json["content"][0]["type"], "text");
        assert_eq!(json["content"][1]["type"], "image_url");
    }

    #[test]
    fn finalize_openai_tool_calls_assembles_args_per_index() {
        use std::collections::HashMap;
        let mut acc: HashMap<u32, OpenAiToolCallAcc> = HashMap::new();
        acc.insert(
            0,
            OpenAiToolCallAcc {
                id: "call_a".into(),
                name: "echo".into(),
                args: r#"{"text":"hi"}"#.into(),
            },
        );
        acc.insert(
            1,
            OpenAiToolCallAcc {
                id: "call_b".into(),
                name: "lookup".into(),
                args: r#"{"key":42}"#.into(),
            },
        );
        let calls = finalize_openai_tool_calls(acc);
        assert_eq!(calls.len(), 2);
        // index ordering preserved
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].arguments, serde_json::json!({"text": "hi"}));
        assert_eq!(calls[1].id, "call_b");
        assert_eq!(calls[1].arguments, serde_json::json!({"key": 42}));
    }

    #[test]
    fn finalize_openai_tool_calls_emits_parse_error_sentinel_on_bad_json() {
        use std::collections::HashMap;
        let mut acc: HashMap<u32, OpenAiToolCallAcc> = HashMap::new();
        acc.insert(
            0,
            OpenAiToolCallAcc {
                id: "call_x".into(),
                name: "broken".into(),
                args: "this is not json".into(),
            },
        );
        let calls = finalize_openai_tool_calls(acc);
        assert_eq!(calls.len(), 1);
        assert!(calls[0].arguments.get("__tool_arg_parse_error").is_some());
        assert_eq!(
            calls[0].arguments.get("__raw_arguments").unwrap(),
            "this is not json"
        );
    }

    #[test]
    fn accumulate_openai_delta_concatenates_args() {
        use async_openai::types::{ChatCompletionMessageToolCallChunk, FunctionCallStream};
        use std::collections::HashMap;

        let mut acc: HashMap<u32, OpenAiToolCallAcc> = HashMap::new();

        // First delta: id, name, partial args.
        accumulate_openai_delta(
            &mut acc,
            &[ChatCompletionMessageToolCallChunk {
                index: 0,
                id: Some("call_1".into()),
                r#type: None,
                function: Some(FunctionCallStream {
                    name: Some("echo".into()),
                    arguments: Some(r#"{"text""#.into()),
                }),
            }],
        );

        // Second delta: only more args.
        accumulate_openai_delta(
            &mut acc,
            &[ChatCompletionMessageToolCallChunk {
                index: 0,
                id: None,
                r#type: None,
                function: Some(FunctionCallStream {
                    name: None,
                    arguments: Some(r#":"hi"}"#.into()),
                }),
            }],
        );

        let entry = acc.get(&0).unwrap();
        assert_eq!(entry.id, "call_1");
        assert_eq!(entry.name, "echo");
        assert_eq!(entry.args, r#"{"text":"hi"}"#);
    }

    #[test]
    fn finalize_anthropic_tool_calls_assembles_args_per_index() {
        use std::collections::HashMap;
        let mut acc: HashMap<usize, AnthropicToolCallAccumulator> = HashMap::new();
        acc.insert(
            0,
            AnthropicToolCallAccumulator {
                id: "toolu_a".into(),
                name: "echo".into(),
                args: r#"{"text":"hi"}"#.into(),
            },
        );
        acc.insert(
            1,
            AnthropicToolCallAccumulator {
                id: "toolu_b".into(),
                name: "lookup".into(),
                args: r#"{"key":42}"#.into(),
            },
        );
        let calls = finalize_anthropic_tool_calls(acc);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "toolu_a");
        assert_eq!(calls[0].arguments, serde_json::json!({"text": "hi"}));
        assert_eq!(calls[1].id, "toolu_b");
    }

    #[test]
    fn finalize_anthropic_tool_calls_emits_sentinel_on_bad_json() {
        use std::collections::HashMap;
        let mut acc: HashMap<usize, AnthropicToolCallAccumulator> = HashMap::new();
        acc.insert(
            0,
            AnthropicToolCallAccumulator {
                id: "toolu_x".into(),
                name: "broken".into(),
                args: "junk".into(),
            },
        );
        let calls = finalize_anthropic_tool_calls(acc);
        assert!(calls[0].arguments.get("__tool_arg_parse_error").is_some());
        assert_eq!(calls[0].arguments.get("__raw_arguments").unwrap(), "junk");
    }

    #[test]
    fn finalize_anthropic_tool_calls_treats_empty_args_as_empty_object() {
        // Anthropic emits no input deltas when a tool needs no arguments.
        // The accumulator's args is "" and serde_json::from_str("") fails, so the
        // sentinel would fire. We want empty input to map to {} instead.
        use std::collections::HashMap;
        let mut acc: HashMap<usize, AnthropicToolCallAccumulator> = HashMap::new();
        acc.insert(
            0,
            AnthropicToolCallAccumulator {
                id: "toolu_empty".into(),
                name: "noop".into(),
                args: String::new(),
            },
        );
        let calls = finalize_anthropic_tool_calls(acc);
        assert_eq!(calls[0].arguments, serde_json::json!({}));
    }

    #[test]
    fn finalize_anthropic_tool_calls_sorts_indices_when_inserted_out_of_order() {
        // Reviewer of T5 flagged that the sort guarantee was tested only with
        // already-ordered insertions. Verify the sort kicks in when HashMap
        // iteration order would otherwise be wrong.
        use std::collections::HashMap;
        let mut acc: HashMap<usize, AnthropicToolCallAccumulator> = HashMap::new();
        // Insert higher index first.
        acc.insert(
            2,
            AnthropicToolCallAccumulator {
                id: "two".into(),
                name: "two".into(),
                args: r#"{"i":2}"#.into(),
            },
        );
        acc.insert(
            0,
            AnthropicToolCallAccumulator {
                id: "zero".into(),
                name: "zero".into(),
                args: r#"{"i":0}"#.into(),
            },
        );
        acc.insert(
            1,
            AnthropicToolCallAccumulator {
                id: "one".into(),
                name: "one".into(),
                args: r#"{"i":1}"#.into(),
            },
        );
        let calls = finalize_anthropic_tool_calls(acc);
        assert_eq!(calls[0].id, "zero");
        assert_eq!(calls[1].id, "one");
        assert_eq!(calls[2].id, "two");
    }
}
