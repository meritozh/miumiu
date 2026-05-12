use crate::agent::types::AgentTool;
use crate::llm::secret::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ── Task type & routing ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    Chat,
    MemoryJudge,
    MemoryExtract,
    General,
}

pub const REQUIRED_TASK_TYPES: [TaskType; 4] = [
    TaskType::Chat,
    TaskType::MemoryJudge,
    TaskType::MemoryExtract,
    TaskType::General,
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteConfig {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub providers: HashMap<String, LlmProviderConfig>,
    pub routing: HashMap<TaskType, RouteConfig>,
}

// ── Chat request / message types ─────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRequest {
    pub messages: Vec<ChatMessage>,
    pub task_type: TaskType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<AgentTool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", content = "content")]
pub enum ChatMessage {
    #[serde(rename = "system")]
    System(String),
    #[serde(rename = "user")]
    User(String),
    #[serde(rename = "user_parts")]
    UserParts(Vec<ChatContentPart>),
    #[serde(rename = "assistant")]
    Assistant(String),
    #[serde(rename = "assistant_parts")]
    AssistantParts(Vec<ChatContentPart>),
    #[serde(rename = "tool")]
    Tool {
        tool_call_id: String,
        content: String,
    },
    #[serde(rename = "tool_parts")]
    ToolParts {
        tool_call_id: String,
        content: Vec<ChatContentPart>,
    },
}

impl ChatMessage {
    pub fn role(&self) -> &'static str {
        match self {
            ChatMessage::System(_) => "system",
            ChatMessage::User(_) | ChatMessage::UserParts(_) => "user",
            ChatMessage::Assistant(_) | ChatMessage::AssistantParts(_) => "assistant",
            ChatMessage::Tool { .. } | ChatMessage::ToolParts { .. } => "tool",
        }
    }

    pub fn text_for_storage(&self) -> String {
        match self {
            ChatMessage::System(s) | ChatMessage::User(s) | ChatMessage::Assistant(s) => s.clone(),
            ChatMessage::UserParts(parts)
            | ChatMessage::AssistantParts(parts)
            | ChatMessage::ToolParts { content: parts, .. } => content_parts_text(parts),
            ChatMessage::Tool { content, .. } => content.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ChatContentPart {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

impl ChatContentPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "sourceType", rename_all = "camelCase")]
pub enum ImageSource {
    LocalPath { path: String },
    DataUrl { data_url: String },
    Base64 { mime_type: String, data: String },
}

fn content_parts_text(parts: &[ChatContentPart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            ChatContentPart::Text { text } => text.clone(),
            ChatContentPart::Image { source, alt } => {
                let label = alt.as_deref().unwrap_or("image");
                match source {
                    ImageSource::LocalPath { path } => format!("[{label}: {path}]"),
                    ImageSource::DataUrl { .. } => format!("[{label}: data URL image]"),
                    ImageSource::Base64 { mime_type, .. } => {
                        format!("[{label}: base64 {mime_type} image]")
                    }
                }
            }
            ChatContentPart::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => {
                if *is_error {
                    format!("[tool result {tool_call_id} error: {content}]")
                } else {
                    format!("[tool result {tool_call_id}: {content}]")
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ── Response types ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AssistantMessage {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub stop_reason: StopReason,
}

/// Why the model stopped generating. Mapped from each provider's native enum so
/// downstream code never has to know about `format!("{:?}", FinishReason)` or
/// the Anthropic string set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Natural end of generation.
    Stop,
    /// Hit the max-tokens limit.
    Length,
    /// Model wants to call one or more tools.
    ToolCalls,
    /// Provider-specific filtered output.
    ContentFilter,
    /// Anything not covered above; carries the raw label so callers can log
    /// it without losing information.
    Other(String),
    /// No reason was reported by the provider.
    Unknown,
}

impl StopReason {
    pub fn from_openai(reason: async_openai::types::FinishReason) -> Self {
        use async_openai::types::FinishReason as Fr;
        match reason {
            Fr::Stop => StopReason::Stop,
            Fr::Length => StopReason::Length,
            Fr::ToolCalls | Fr::FunctionCall => StopReason::ToolCalls,
            Fr::ContentFilter => StopReason::ContentFilter,
        }
    }

    pub fn from_anthropic(reason: &str) -> Self {
        match reason {
            "end_turn" | "stop_sequence" => StopReason::Stop,
            "max_tokens" => StopReason::Length,
            "tool_use" => StopReason::ToolCalls,
            "" => StopReason::Unknown,
            other => StopReason::Other(other.to_string()),
        }
    }
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopReason::Stop => f.write_str("stop"),
            StopReason::Length => f.write_str("length"),
            StopReason::ToolCalls => f.write_str("tool_calls"),
            StopReason::ContentFilter => f.write_str("content_filter"),
            StopReason::Unknown => f.write_str("unknown"),
            StopReason::Other(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

// ── Streaming types ──────────────────────────────────────────────────

/// One unit of an LLM streaming response. Provider impls accumulate raw deltas
/// (text + tool-call arg fragments) and emit at most one `Completed` per
/// message with fully-assembled tool calls.
#[derive(Debug, Clone)]
pub enum StreamChunk {
    TextDelta(String),
    Completed {
        tool_calls: Vec<ToolCall>,
        stop_reason: StopReason,
    },
    Error(String),
}
