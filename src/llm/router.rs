use crate::agent::types::AgentEvent;
use crate::llm::config::{resolve_api_key, resolve_route, ResolvedRoute};
use crate::llm::types::{AssistantMessage, ChatMessage, ChatRequest, LlmConfig, ToolCall};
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
            "anthropic" => self.chat_anthropic(request, &api_key, &resolved).await,
            _ => self.chat_openai(request, &api_key, &resolved).await,
        }
    }

    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<AgentEvent>> {
        let resolved = resolve_route(&self.config, request.task_type)?;
        let api_key = resolve_api_key(&resolved.provider_config, &resolved.route.provider);

        match resolved.route.provider.as_str() {
            "anthropic" => self.stream_anthropic(request, &api_key, &resolved).await,
            _ => self.stream_openai(request, &api_key, &resolved).await,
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
            .map(|tc| ToolCall {
                id: tc.id,
                name: tc.function.name,
                arguments: serde_json::from_str(&tc.function.arguments)
                    .unwrap_or(serde_json::Value::Null),
            })
            .collect();

        Ok(AssistantMessage {
            content: choice.message.content,
            tool_calls,
            stop_reason: choice
                .finish_reason
                .map(|r| format!("{r:?}"))
                .unwrap_or_default(),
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
                                let reason_str = format!("{reason:?}");
                                if tx
                                    .send(AgentEvent::Done {
                                        stop_reason: reason_str,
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
            stop_reason: response.stop_reason.unwrap_or_default(),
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
                                        stop_reason: reason,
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
