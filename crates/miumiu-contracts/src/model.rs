use std::pin::Pin;

use crate::llm::{
    AssistantMessage, ChatContentPart, ChatMessage, ChatRequest, ImageSource, ModelInfo,
    ProviderId, ReasoningEffort, RouteConfig, SecretString, StopReason, TokenUsage,
    ToolCall as LegacyToolCall,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    None,
    Env(String),
    Config,
    Subscription,
}

impl KeySource {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::None => "---",
            Self::Env(_) => "env",
            Self::Config => "cfg",
            Self::Subscription => "sub",
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    Catalog,
    UserOverride,
    UserAdded,
}

#[derive(Debug, Clone)]
pub struct ProviderEntry {
    pub id: ProviderId,
    pub api_key: Option<SecretString>,
    pub base_url: Option<String>,
    /// Optional `x-session-id` header value for providers that need it.
    /// `None` means the header is omitted (no production default).
    pub session_id: Option<String>,
    pub key_source: KeySource,
    pub enabled: bool,
    pub model_count: usize,
}

impl ProviderEntry {
    pub fn is_authenticated(&self) -> bool {
        self.api_key.is_some() || self.key_source == KeySource::Subscription
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub info: ModelInfo,
    pub source: ModelSource,
}

#[derive(Debug, Clone)]
pub struct RoutedModel {
    pub provider: ProviderEntry,
    pub model: ResolvedModel,
    /// Owned (not borrowed) so it can outlive the routing read-lock guard.
    /// `RouteConfig` is two `String`s — cheap to clone.
    pub route: RouteConfig,
}

/// Builds a model for the authenticated route. The provider owns the wire implementation.
pub trait ProviderModel: Send + Sync + 'static {
    const ID: ProviderId;
    fn model(
        &self,
        route: &RoutedModel,
        key: &str,
    ) -> anyhow::Result<std::sync::Arc<dyn ModelClient>>;
}

/// Single model completion, including configured route and fallback policy.
#[async_trait::async_trait]
pub trait ModelCompletion: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
}

// ── Canonical model protocol types ───────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningProviderKind {
    AnthropicThinking,
    AnthropicRedacted,
    OpenAiResponses,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelToolCall {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub name: String,
    pub arguments: serde_json::Value,
}

impl ModelToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: serde_json::Value) -> Self {
        Self {
            id: id.into(),
            call_id: None,
            name: name.into(),
            arguments,
        }
    }

    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = Some(call_id.into());
        self
    }

    /// Logical correlation identifier shared with the matching tool result.
    pub fn correlation_id(&self) -> &str {
        self.call_id.as_deref().unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultContent {
    Text { text: String },
    Image { source: ImageSource },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserContent {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
    },
    ToolResult {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        content: Vec<ToolResultContent>,
        #[serde(default)]
        is_error: bool,
    },
}

impl UserContent {
    pub fn tool_result(
        id: impl Into<String>,
        call_id: Option<String>,
        text: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            id: id.into(),
            call_id,
            content: vec![ToolResultContent::Text { text: text.into() }],
            is_error,
        }
    }

    pub fn tool_result_correlation_id(&self) -> Option<&str> {
        match self {
            Self::ToolResult { id, call_id, .. } => Some(call_id.as_deref().unwrap_or(id)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantContent {
    Text {
        text: String,
    },
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        summary: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_kind: Option<ReasoningProviderKind>,
    },
    ToolCall(ModelToolCall),
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum ModelMessage {
    System {
        content: String,
    },
    User {
        content: Vec<UserContent>,
    },
    Assistant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        content: Vec<AssistantContent>,
    },
}

impl ModelMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System {
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: vec![UserContent::Text {
                text: content.into(),
            }],
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::Assistant {
            id: None,
            content: vec![AssistantContent::Text {
                text: content.into(),
            }],
        }
    }

    pub fn is_orphan_tool_result(&self) -> bool {
        matches!(
            self,
            Self::User { content } if matches!(content.first(), Some(UserContent::ToolResult { .. }))
        )
    }

    pub fn from_chat_message(msg: &ChatMessage) -> anyhow::Result<Self> {
        Ok(match msg {
            ChatMessage::System(text) => Self::System {
                content: text.clone(),
            },
            ChatMessage::User(text) => Self::user(text),
            ChatMessage::UserParts(parts) => {
                anyhow::ensure!(
                    !parts.is_empty(),
                    "UserParts must contain at least one content block"
                );
                let content = parts
                    .iter()
                    .map(user_content_from_chat_part)
                    .collect::<Vec<_>>();
                Self::User { content }
            }
            ChatMessage::Assistant(text) => Self::assistant(text),
            ChatMessage::AssistantParts(parts) => {
                let mut buf = String::new();
                for part in parts {
                    if let ChatContentPart::Text { text } = part {
                        buf.push_str(text);
                    }
                }
                Self::assistant(buf)
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => Self::User {
                content: vec![UserContent::tool_result(
                    tool_call_id.clone(),
                    None,
                    content.clone(),
                    false,
                )],
            },
            ChatMessage::ToolParts {
                tool_call_id,
                content,
            } => {
                anyhow::ensure!(
                    !content.is_empty(),
                    "ToolParts must contain at least one content block"
                );
                let blocks = content.iter().map(tool_result_content_from_chat_part).collect();
                Self::User {
                    content: vec![UserContent::ToolResult {
                        id: tool_call_id.clone(),
                        call_id: None,
                        content: blocks,
                        is_error: false,
                    }],
                }
            }
        })
    }

    pub fn to_chat_messages(messages: &[Self]) -> Vec<ChatMessage> {
        let mut out = Vec::new();
        for message in messages {
            match message {
                Self::System { content } => out.push(ChatMessage::System(content.clone())),
                Self::User { content } => {
                    let mut text_parts = Vec::new();
                    let flush_text = |parts: &mut Vec<String>, out: &mut Vec<ChatMessage>| {
                        if !parts.is_empty() {
                            out.push(ChatMessage::User(std::mem::take(parts).join("\n")));
                        }
                    };
                    for item in content {
                        match item {
                            UserContent::Text { text } => text_parts.push(text.clone()),
                            UserContent::Image { .. } => text_parts.push("[image]".to_string()),
                            UserContent::ToolResult { id, content, .. } => {
                                flush_text(&mut text_parts, &mut out);
                                out.push(ChatMessage::Tool {
                                    tool_call_id: id.clone(),
                                    content: tool_result_text(content),
                                });
                            }
                        }
                    }
                    flush_text(&mut text_parts, &mut out);
                }
                Self::Assistant { content, .. } => {
                    let mut text = String::new();
                    for item in content {
                        match item {
                            AssistantContent::Text { text: t } => text.push_str(t),
                            AssistantContent::ToolCall(tc) => {
                                text.push_str(&format!(
                                    "\n[tool call: {}({})]",
                                    tc.name, tc.arguments
                                ));
                            }
                            AssistantContent::Reasoning { .. } => {}
                        }
                    }
                    out.push(ChatMessage::Assistant(text));
                }
            }
        }
        out
    }

    pub fn text_estimate(&self) -> String {
        match self {
            Self::System { content } => content.clone(),
            Self::User { content } => content
                .iter()
                .filter_map(|item| match item {
                    UserContent::Text { text } => Some(text.clone()),
                    UserContent::ToolResult { content, .. } => Some(
                        content
                            .iter()
                            .filter_map(|part| match part {
                                ToolResultContent::Text { text } => Some(text.clone()),
                                ToolResultContent::Image { .. } => None,
                            })
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    UserContent::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
            Self::Assistant { content, .. } => content
                .iter()
                .filter_map(|item| match item {
                    AssistantContent::Text { text } => Some(text.clone()),
                    AssistantContent::ToolCall(tc) => Some(format!("{} {}", tc.name, tc.arguments)),
                    AssistantContent::Reasoning { .. } => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

fn user_content_from_chat_part(part: &ChatContentPart) -> UserContent {
    match part {
        ChatContentPart::Text { text } => UserContent::Text { text: text.clone() },
        ChatContentPart::Image { source, .. } => UserContent::Image {
            source: source.clone(),
        },
        ChatContentPart::ToolResult {
            tool_call_id,
            content,
            is_error,
        } => UserContent::tool_result(tool_call_id.clone(), None, content.clone(), *is_error),
    }
}

fn tool_result_content_from_chat_part(part: &ChatContentPart) -> ToolResultContent {
    match part {
        ChatContentPart::Text { text } => ToolResultContent::Text { text: text.clone() },
        ChatContentPart::Image { source, .. } => ToolResultContent::Image {
            source: source.clone(),
        },
        ChatContentPart::ToolResult { content, .. } => ToolResultContent::Text {
            text: content.clone(),
        },
    }
}

fn tool_result_text(content: &[ToolResultContent]) -> String {
    content
        .iter()
        .filter_map(|item| match item {
            ToolResultContent::Text { text } => Some(text.as_str()),
            ToolResultContent::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub messages: Vec<ModelMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ModelToolDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_output_limit: Option<u32>,
    #[serde(default)]
    pub supports_reasoning: bool,
}

impl ModelRequest {
    pub fn from_chat_request(req: &ChatRequest, routed: &RoutedModel) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !req.messages.is_empty(),
            "ChatRequest must contain at least one message"
        );
        let leading_system = matches!(req.messages.first(), Some(ChatMessage::System(_)));
        let system = req
            .system_prompt
            .as_deref()
            .filter(|prompt| !prompt.is_empty() && !leading_system)
            .map(str::to_owned);
        let messages = req
            .messages
            .iter()
            .map(ModelMessage::from_chat_message)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let tools = req
            .tools
            .iter()
            .map(|tool| ModelToolDefinition {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters_schema.clone(),
            })
            .collect();
        Ok(Self {
            model: routed.route.model.clone(),
            system,
            messages,
            tools,
            max_tokens: req.max_tokens.map(u64::from),
            temperature: req.temperature,
            reasoning_effort: req.reasoning_effort.or(routed.route.reasoning_effort),
            model_output_limit: (routed.model.info.limit.output > 0)
                .then_some(routed.model.info.limit.output),
            supports_reasoning: routed.model.info.capabilities.reasoning,
        })
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub content: Vec<AssistantContent>,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

impl ModelResponse {
    pub fn into_assistant_message(self) -> AssistantMessage {
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        for item in self.content {
            match item {
                AssistantContent::Text { text: chunk } => text.push_str(&chunk),
                AssistantContent::ToolCall(tc) => {
                    let id = tc.correlation_id().to_string();
                    tool_calls.push(LegacyToolCall {
                        id,
                        name: tc.name,
                        arguments: tc.arguments,
                    });
                }
                AssistantContent::Reasoning { .. } => {}
            }
        }
        let content = (!text.is_empty()).then_some(text);
        AssistantMessage {
            usage: self.usage,
            content,
            tool_calls,
            stop_reason: self.stop_reason,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelStreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallDelta,
    ToolCall(ModelToolCall),
    Completed(ModelResponse),
}

pub type ModelStream =
    Pin<Box<dyn futures_core::Stream<Item = Result<ModelStreamEvent, ModelError>> + Send>>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    #[error("HTTP {status}: {message}")]
    Http {
        status: u16,
        message: String,
        retry_after_ms: Option<u64>,
    },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("stream error: {0}")]
    Stream(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
}

impl ModelError {
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Http { status, .. } => {
                matches!(status, 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529)
            }
            Self::Transport(_) | Self::Stream(_) => true,
            Self::Protocol(_) | Self::InvalidRequest(_) => false,
        }
    }

    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::Http { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }
}

#[async_trait::async_trait]
pub trait ModelClient: Send + Sync {
    fn model_id(&self) -> &str;
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError>;
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError>;
}

#[async_trait::async_trait]
impl<T: ModelClient + ?Sized> ModelClient for std::sync::Arc<T> {
    fn model_id(&self) -> &str {
        (**self).model_id()
    }

    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        (**self).complete(request).await
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
        (**self).stream(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{
        AgentTool, Capabilities, Modalities, Modality, ModelLimit, TaskType,
    };
    use serde_json::json;

    fn sample_routed(provider: ProviderId, reasoning: bool) -> RoutedModel {
        RoutedModel {
            provider: ProviderEntry {
                id: provider,
                api_key: Some(SecretString::from("k")),
                base_url: None,
                session_id: None,
                key_source: KeySource::Config,
                enabled: true,
                model_count: 1,
            },
            model: ResolvedModel {
                info: ModelInfo {
                    id: "test-model".into(),
                    provider,
                    name: "Test".into(),
                    family: None,
                    limit: ModelLimit {
                        context: 128_000,
                        output: 8_192,
                        input: None,
                    },
                    capabilities: Capabilities {
                        tools: true,
                        reasoning,
                        attachment: true,
                        modalities: Modalities {
                            input: vec![Modality::Text, Modality::Image],
                            output: vec![Modality::Text],
                        },
                    },
                    cost: None,
                },
                source: ModelSource::Catalog,
            },
            route: RouteConfig {
                provider: provider.as_route_name().into(),
                model: "test-model".into(),
                fallback: None,
                reasoning_effort: Some(ReasoningEffort::Medium),
            },
        }
    }

    #[test]
    fn model_message_round_trips_and_converts_chat_messages() {
        let messages = vec![
            ModelMessage::system("be concise"),
            ModelMessage::from_chat_message(&ChatMessage::UserParts(vec![
                ChatContentPart::text("look"),
                ChatContentPart::Image {
                    source: ImageSource::Base64 {
                        mime_type: "image/png".into(),
                        data: "aGVsbG8=".into(),
                    },
                    alt: None,
                },
            ]))
            .unwrap(),
            ModelMessage::Assistant {
                id: Some("msg_1".into()),
                content: vec![
                    AssistantContent::Reasoning {
                        id: Some("rs_1".into()),
                        summary: vec!["thought".into()],
                        text: Some("detail".into()),
                        signature: Some("sig".into()),
                        encrypted: None,
                        provider_kind: Some(ReasoningProviderKind::AnthropicThinking),
                    },
                    AssistantContent::ToolCall(
                        ModelToolCall::new("fc_1", "read", json!({"path": "a.rs"}))
                            .with_call_id("call_1"),
                    ),
                ],
            },
            ModelMessage::User {
                content: vec![UserContent::tool_result(
                    "fc_1",
                    Some("call_1".into()),
                    "ok",
                    false,
                )],
            },
        ];

        let serialized = serde_json::to_string(&messages).unwrap();
        let decoded: Vec<ModelMessage> = serde_json::from_str(&serialized).unwrap();
        assert_eq!(decoded, messages);
        assert!(decoded[3].is_orphan_tool_result());
        assert!(!decoded[1].is_orphan_tool_result());

        let chat = ModelMessage::to_chat_messages(&decoded);
        assert!(matches!(&chat[0], ChatMessage::System(s) if s == "be concise"));
        assert!(matches!(&chat[1], ChatMessage::User(s) if s == "look\n[image]"));
        assert!(matches!(&chat[2], ChatMessage::Assistant(s) if s.contains("read")));
        assert!(matches!(&chat[3], ChatMessage::Tool { tool_call_id, content } if tool_call_id == "fc_1" && content == "ok"));
    }

    #[test]
    fn model_request_conversion_error_classification_and_tool_correlation() {
        let empty = ChatRequest {
            messages: vec![],
            task_type: TaskType::Chat,
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            tools: vec![],
            reasoning_effort: None,
        };
        let routed = sample_routed(ProviderId::OpenAi, true);
        assert!(ModelRequest::from_chat_request(&empty, &routed).is_err());

        let req = ChatRequest {
            messages: vec![ChatMessage::User("hi".into())],
            task_type: TaskType::Chat,
            system_prompt: Some("sys".into()),
            max_tokens: Some(1024),
            temperature: Some(0.2),
            tools: vec![AgentTool {
                name: "echo".into(),
                description: "echo".into(),
                parameters_schema: json!({"type": "object"}),
            }],
            reasoning_effort: None,
        };
        let model_req = ModelRequest::from_chat_request(&req, &routed).unwrap();
        assert_eq!(model_req.system.as_deref(), Some("sys"));
        assert_eq!(model_req.reasoning_effort, Some(ReasoningEffort::Medium));
        assert_eq!(model_req.model_output_limit, Some(8_192));
        assert!(model_req.supports_reasoning);
        assert_eq!(model_req.tools.len(), 1);

        let tc = ModelToolCall::new("fc_1", "echo", json!({})).with_call_id("call_1");
        assert_eq!(tc.correlation_id(), "call_1");
        assert_eq!(ModelToolCall::new("tool_1", "echo", json!({})).correlation_id(), "tool_1");

        assert!(ModelError::Http { status: 429, message: "rate limit".into(), retry_after_ms: Some(1500) }.is_transient());
        assert!(ModelError::Http { status: 529, message: "overloaded".into(), retry_after_ms: None }.is_transient());
        assert!(!ModelError::Http { status: 400, message: "bad request".into(), retry_after_ms: None }.is_transient());
        assert!(ModelError::Transport("timeout".into()).is_transient());
        assert!(!ModelError::InvalidRequest("bad".into()).is_transient());
    }
}
