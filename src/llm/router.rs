use crate::agent::types::AgentEvent;
use crate::llm::config::{resolve_api_key, resolve_route, ResolvedRoute};
use crate::llm::types::{AssistantMessage, ChatMessage, ChatRequest, LlmConfig, StopReason, ToolCall};
use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub struct LlmRouter {
    config: LlmConfig,
}

#[async_trait]
pub trait LlmRouterTrait: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<AgentEvent>>;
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
            "anthropic" => self.chat_anthropic(request, api_key.expose(), &resolved).await,
            _ => self.chat_openai(request, api_key.expose(), &resolved).await,
        }
    }

    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<AgentEvent>> {
        let resolved = resolve_route(&self.config, request.task_type)?;
        let api_key = resolve_api_key(&resolved.provider_config, &resolved.route.provider);

        match resolved.route.provider.as_str() {
            "anthropic" => self.stream_anthropic(request, api_key.expose(), &resolved).await,
            _ => self.stream_openai(request, api_key.expose(), &resolved).await,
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
                let arguments = match serde_json::from_str::<serde_json::Value>(
                    &tc.function.arguments,
                ) {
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
    ) -> anyhow::Result<ReceiverStream<AgentEvent>> {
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
            let mut stream = std::pin::pin!(stream);
            while let Some(result) = stream.next().await {
                match result {
                    Ok(chunk) => {
                        for choice in chunk.choices {
                            if let Some(content) = choice.delta.content {
                                if tx
                                    .send(AgentEvent::TextDelta { delta: content })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            if let Some(reason) = choice.finish_reason {
                                if tx
                                    .send(AgentEvent::Done {
                                        stop_reason: StopReason::from_openai(reason),
                                    })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx
                            .send(AgentEvent::Error {
                                message: e.to_string(),
                            })
                            .await;
                        return;
                    }
                }
            }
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
    ) -> anyhow::Result<ReceiverStream<AgentEvent>> {
        use async_anthropic::types::{
            ContentBlockDelta, CreateMessagesRequestBuilder, MessagesStreamEvent,
        };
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
            let mut stream = std::pin::pin!(stream);
            while let Some(result) = stream.next().await {
                match result {
                    Ok(event) => match event {
                        MessagesStreamEvent::ContentBlockDelta { delta, .. } => {
                            let ContentBlockDelta::TextDelta { text } = delta;
                            if tx
                                .send(AgentEvent::TextDelta { delta: text })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        MessagesStreamEvent::MessageDelta { delta, .. } => {
                            if let Some(reason) = delta.stop_reason {
                                if tx
                                    .send(AgentEvent::Done {
                                        stop_reason: StopReason::from_anthropic(&reason),
                                    })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                        _ => {}
                    },
                    Err(e) => {
                        let _ = tx
                            .send(AgentEvent::Error {
                                message: e.to_string(),
                            })
                            .await;
                        return;
                    }
                }
            }
        });

        Ok(ReceiverStream::new(rx))
    }
}

// ── Tool conversion helpers ──────────────────────────────────────────

fn build_openai_tools(
    tools: &[crate::agent::types::AgentTool],
) -> anyhow::Result<Vec<async_openai::types::ChatCompletionTool>> {
    use async_openai::types::{
        ChatCompletionToolArgs, ChatCompletionToolType, FunctionObjectArgs,
    };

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
        ChatCompletionRequestAssistantMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestToolMessage, ChatCompletionRequestToolMessageContent,
        ChatCompletionRequestUserMessage,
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
            ChatMessage::Assistant(s) => {
                out.push(ChatCompletionRequestAssistantMessage::from(s.as_str()).into());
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
        }
    }

    out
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
            ChatMessage::Assistant(s) => {
                out.push(
                    MessageBuilder::default()
                        .role(MessageRole::Assistant)
                        .content(s.as_str())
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
}
