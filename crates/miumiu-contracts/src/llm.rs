pub use crate::secret::SecretString;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;

// ── Task type & routing ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    Chat,
    General,
    TopicRouter,
    /// The memory distiller's one call per round. Optional: without a
    /// `memory` route it runs on `general`.
    Memory,
}

pub const REQUIRED_TASK_TYPES: [TaskType; 2] = [TaskType::Chat, TaskType::General];

/// Routing keys of the retired `memory_dream` and `memory_lawyer` task types,
/// deleted with the Dream/Lawyer pipeline. Setup wrote both into every
/// config.json, so they are accepted and dropped; any other unknown routing
/// key is still an error.
const RETIRED_ROUTING_KEYS: [&str; 2] = ["memory_dream", "memory_lawyer"];

fn deserialize_routing<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<TaskType, RouteConfig>, D::Error> {
    use serde::de::{value::StringDeserializer, Error as _};
    HashMap::<String, serde_json::Value>::deserialize(deserializer)?
        .into_iter()
        .filter(|(key, _)| !RETIRED_ROUTING_KEYS.contains(&key.as_str()))
        .map(|(key, route)| {
            let task = TaskType::deserialize(StringDeserializer::<D::Error>::new(key))?;
            let route = RouteConfig::deserialize(route).map_err(D::Error::custom)?;
            Ok((task, route))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteConfig {
    pub provider: String,
    pub model: String,
    /// Optional fallback provider+model to try if the primary route fails
    /// after retries. Useful for resilience when a provider is down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Box<RouteConfig>>,
    #[serde(
        default,
        rename = "reasoningEffort",
        alias = "reasoning_effort",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Optional opaque `x-session-id` request header sent by providers that
    /// require it (e.g. the Custom Responses relay). `None`/empty means the
    /// header is omitted; there is no production default test value. The
    /// `MIUMIU_CUSTOM_SESSION_ID` environment variable is a fallback only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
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
    #[serde(default, deserialize_with = "deserialize_routing")]
    pub routing: HashMap<TaskType, RouteConfig>,
    /// If set, only these providers are exposed regardless of catalog content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_providers: Option<Vec<ProviderId>>,
    /// Providers to hide regardless of catalog content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_providers: Vec<ProviderId>,
    /// Provider boundary for background requests that carry conversation
    /// content: topic routing and memory distillation.
    ///
    /// The chat route's primary provider is trusted implicitly because it
    /// already receives the conversation. Any other provider a background
    /// route uses (including a fallback) must be listed explicitly. The
    /// `memoryInference` name predates the deletion of the Dream/Lawyer pipeline.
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
    /// Providers allowed to receive conversation content even when they differ
    /// from the configured primary chat provider. Empty is the safe default.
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
}

impl ProviderId {
    pub const ALL: [ProviderId; 3] = [
        ProviderId::Codex,
        ProviderId::Anthropic,
        ProviderId::OpenAi,
    ];

    /// Canonical string used in `RouteConfig::provider` and on the wire.
    pub fn as_route_name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
        }
    }

    pub fn from_route_name(name: &str) -> Option<Self> {
        Some(match name {
            "codex" => Self::Codex,
            "anthropic" => Self::Anthropic,
            "openai" => Self::OpenAi,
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
        })
    }

    pub fn uses_subscription(self) -> bool {
        self == Self::Codex
    }

    pub const fn meta(self) -> ProviderMeta {
        match self {
            Self::Codex => ProviderMeta { label: "Codex (ChatGPT)", default_base_url: "", default_model: "gpt-5.4" },
            Self::Anthropic => ProviderMeta { label: "Anthropic", default_base_url: "https://api.anthropic.com", default_model: "claude-sonnet-4-5" },
            Self::OpenAi => ProviderMeta { label: "OpenAI", default_base_url: "https://api.openai.com/v1", default_model: "gpt-4o" },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderMeta {
    pub label: &'static str,
    pub default_base_url: &'static str,
    pub default_model: &'static str,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "sourceType", rename_all = "camelCase")]
pub enum ImageSource {
    LocalPath { path: String },
    DataUrl { data_url: String },
    Base64 { mime_type: String, data: String },
}

pub fn content_parts_text(parts: &[ChatContentPart]) -> String {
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
    pub usage: Option<TokenUsage>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Cached (read) input tokens the provider reported.
    ///
    /// `None` => provider did not report the field at all.
    /// `Some(0)` => provider reported it and it was a genuine cache miss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    /// Tokens the provider wrote into its prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Reasoning / thinking tokens consumed by the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl TokenUsage {
    /// Map an OpenAI **Responses API** `usage` object onto [`TokenUsage`].
    pub fn from_openai_responses_usage(raw: &serde_json::Value) -> Self {
        let input_tokens = raw.get("input_tokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
        let output_tokens = raw.get("output_tokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
        let total_tokens = raw
            .get("total_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(input_tokens.saturating_add(output_tokens));
        let cached_input_tokens = raw
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .or_else(|| raw.get("prompt_tokens_details").and_then(|d| d.get("cached_tokens")))
            .and_then(serde_json::Value::as_u64);
        let cache_write_tokens = raw
            .get("input_tokens_details")
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(serde_json::Value::as_u64);
        let reasoning_tokens = raw
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .or_else(|| raw.get("reasoning_tokens"))
            .and_then(serde_json::Value::as_u64);

        Self {
            input_tokens,
            output_tokens,
            total_tokens,
            cached_input_tokens,
            cache_write_tokens,
            reasoning_tokens,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTool {
    pub name: String,
    pub description: String,
    pub parameters_schema: serde_json::Value,
}

/// Optional run-level resource ceilings. `None` means that resource does not
/// terminate the run; completion, cancellation, and stall detection still do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRunBudget {
    pub max_model_iterations: Option<std::num::NonZeroUsize>,
    pub max_total_tokens: Option<std::num::NonZeroU64>,
    pub max_duration: Option<std::time::Duration>,
}

impl AgentRunBudget {
    /// These ceilings, each no wider than `cap`'s: where only one of the
    /// two sets a ceiling, that one holds.
    pub fn within(&self, cap: &AgentRunBudget) -> Self {
        fn least<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        }
        Self {
            max_model_iterations: least(self.max_model_iterations, cap.max_model_iterations),
            max_total_tokens: least(self.max_total_tokens, cap.max_total_tokens),
            max_duration: least(self.max_duration, cap.max_duration),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AgentRunBudget;
    use std::num::{NonZeroU64, NonZeroUsize};
    use std::time::Duration;

    /// Each ceiling is the tighter of the two, and one only a side sets holds.
    #[test]
    fn a_budget_within_a_cap_keeps_each_tighter_ceiling() {
        let own = AgentRunBudget { max_model_iterations: NonZeroUsize::new(8), max_total_tokens: None, max_duration: Some(Duration::from_secs(5)) };
        let cap = AgentRunBudget { max_model_iterations: NonZeroUsize::new(3), max_total_tokens: NonZeroU64::new(100), max_duration: Some(Duration::from_secs(60)) };
        let within = AgentRunBudget { max_model_iterations: NonZeroUsize::new(3), max_total_tokens: NonZeroU64::new(100), max_duration: Some(Duration::from_secs(5)) };
        assert_eq!(own.within(&cap), within);
        assert_eq!(own.within(&AgentRunBudget::default()), own);
    }
}
