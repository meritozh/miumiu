use crate::agent::types::AgentTool;
use crate::llm::secret::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ── Task type & routing ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    Chat,
    MemoryDream,
    MemoryLawyer,
    General,
}

pub const REQUIRED_TASK_TYPES: [TaskType; 4] = [
    TaskType::Chat,
    TaskType::MemoryDream,
    TaskType::MemoryLawyer,
    TaskType::General,
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteConfig {
    pub provider: String,
    pub model: String,
    /// Optional fallback provider+model to try if the primary route fails
    /// after retries. Useful for resilience when a provider is down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Box<RouteConfig>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// User overrides for catalog models, keyed by model id. Partial — each
    /// non-`None` field deep-merges onto the matching catalog entry; if no
    /// catalog entry matches, the partial must be complete enough to stand
    /// alone (and registers as `ModelSource::UserAdded`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub models: HashMap<String, PartialModelInfo>,
    /// If set, only these model ids are exposed from this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whitelist: Option<Vec<String>>,
    /// Model ids to hide from this provider regardless of catalog content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blacklist: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub providers: HashMap<String, LlmProviderConfig>,
    pub routing: HashMap<TaskType, RouteConfig>,
    /// If set, only these providers are exposed regardless of catalog content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_providers: Option<Vec<ProviderId>>,
    /// Providers to hide regardless of catalog content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_providers: Vec<ProviderId>,
    /// Provider-boundary policy for content-bearing Dream/Lawyer requests.
    ///
    /// The chat route's primary provider is trusted implicitly because it
    /// already receives the conversation. Any independently configured
    /// memory provider (including a fallback) must be listed explicitly.
    #[serde(
        default,
        rename = "memoryInference",
        alias = "memory_inference",
        skip_serializing_if = "MemoryInferenceConfig::is_default"
    )]
    pub memory_inference: MemoryInferenceConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct MemoryInferenceConfig {
    /// Providers allowed to receive memory content even when they differ from
    /// the configured primary chat provider. Empty is the safe default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_providers: Vec<ProviderId>,
}

impl MemoryInferenceConfig {
    fn is_default(&self) -> bool {
        self.trusted_providers.is_empty()
    }
}

// ── Provider id ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ProviderId {
    #[serde(rename = "codex")]
    Codex,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "openrouter")]
    OpenRouter,
    #[serde(rename = "deepseek")]
    DeepSeek,
    #[serde(rename = "zai")]
    ZAi,
    #[serde(rename = "zai-anthropic", alias = "zai_anthropic")]
    ZAiAnthropic,
}

impl ProviderId {
    pub const ALL: [ProviderId; 7] = [
        ProviderId::Codex,
        ProviderId::Anthropic,
        ProviderId::OpenAi,
        ProviderId::OpenRouter,
        ProviderId::DeepSeek,
        ProviderId::ZAi,
        ProviderId::ZAiAnthropic,
    ];

    /// Canonical string used in `RouteConfig::provider` and on the wire.
    pub fn as_route_name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::DeepSeek => "deepseek",
            Self::ZAi => "zai",
            Self::ZAiAnthropic => "zai-anthropic",
        }
    }

    pub fn from_route_name(name: &str) -> Option<Self> {
        Some(match name {
            "codex" => Self::Codex,
            "anthropic" => Self::Anthropic,
            "openai" => Self::OpenAi,
            "openrouter" => Self::OpenRouter,
            "deepseek" => Self::DeepSeek,
            "zai" => Self::ZAi,
            "zai-anthropic" | "zai_anthropic" => Self::ZAiAnthropic,
            _ => return None,
        })
    }

    /// Environment variable scanned for an API key when no config override is
    /// present.
    pub fn api_key_env_var(self) -> Option<&'static str> {
        Some(match self {
            Self::Codex => return None,
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
            Self::OpenRouter => "OPENROUTER_API_KEY",
            Self::DeepSeek => "DEEPSEEK_API_KEY",
            // Both z.ai transports share one credential.
            Self::ZAi | Self::ZAiAnthropic => "ZAI_API_KEY",
        })
    }

    pub fn uses_subscription(self) -> bool {
        self == Self::Codex
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_route_name())
    }
}

// ── Catalog model metadata ───────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: ProviderId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    pub limit: ModelLimit,
    pub capabilities: Capabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(default = "ModelStatus::default")]
    pub status: ModelStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelLimit {
    /// Maximum total context window (input + output) in tokens.
    pub context: u32,
    /// Maximum generated output tokens per request.
    pub output: u32,
    /// Maximum input tokens, if separate from `context`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capabilities {
    pub tools: bool,
    pub reasoning: bool,
    pub attachment: bool,
    pub modalities: Modalities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Modalities {
    pub input: Vec<Modality>,
    pub output: Vec<Modality>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
    Pdf,
}

impl Modality {
    /// One-character badge for compact TUI rendering: T / I / A / V / P.
    pub fn badge(self) -> char {
        match self {
            Self::Text => 'T',
            Self::Image => 'I',
            Self::Audio => 'A',
            Self::Video => 'V',
            Self::Pdf => 'P',
        }
    }
}

/// Pricing in USD per million tokens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cost {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelStatus {
    #[default]
    Active,
    Beta,
    Deprecated,
}

// ── Partial overlays for user overrides ──────────────────────────────

/// Mirror of `ModelInfo` with every field optional. Used in
/// `LlmProviderConfig::models` so users only specify what they override.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialModelInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<PartialModelLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<PartialCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ModelStatus>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialModelLimit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modalities: Option<PartialModalities>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialModalities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<Modality>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Vec<Modality>>,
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

pub(crate) fn content_parts_text(parts: &[ChatContentPart]) -> String {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::agent::types::TokenUsage>,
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
    /// An explicitly configured model-iteration budget was exhausted.
    IterationLimit,
    /// An explicitly configured token budget was exhausted.
    TokenBudget,
    /// An explicitly configured wall-clock deadline was exhausted.
    Deadline,
    /// Anything not covered above; carries the raw label so callers can log
    /// it without losing information.
    Other(String),
    /// No reason was reported by the provider.
    Unknown,
}

impl StopReason {
    /// Parse Anthropic's `stop_reason` wire string. Kept for any caller that
    /// inspects raw Anthropic responses outside the rig router (none today;
    /// retained for symmetry with future provider hooks).
    #[allow(dead_code)]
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
            StopReason::IterationLimit => f.write_str("iteration_limit"),
            StopReason::TokenBudget => f.write_str("token_budget"),
            StopReason::Deadline => f.write_str("deadline"),
            StopReason::Unknown => f.write_str("unknown"),
            StopReason::Other(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_routes_use_dream_and_lawyer_names_only() {
        assert_eq!(
            serde_json::to_value(TaskType::MemoryDream).unwrap(),
            "memory_dream"
        );
        assert_eq!(
            serde_json::to_value(TaskType::MemoryLawyer).unwrap(),
            "memory_lawyer"
        );
        assert!(serde_json::from_str::<TaskType>("\"memory_judge\"").is_err());
        assert!(serde_json::from_str::<TaskType>("\"memory_extract\"").is_err());
    }
}
