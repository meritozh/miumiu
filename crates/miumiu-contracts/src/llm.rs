pub use crate::secret::SecretString;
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

pub fn reasoning_additional_params(
    provider: ProviderId,
    model: &ModelInfo,
    effort: Option<ReasoningEffort>,
) -> Option<serde_json::Value> {
    let effort = effort?;
    if !model.capabilities.reasoning {
        return None;
    }
    match provider {
        ProviderId::OpenAi => {
            let wire = match effort {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "high",
            };
            Some(serde_json::json!({ "reasoning_effort": wire }))
        }
        ProviderId::Codex | ProviderId::Custom => {
            let wire = match effort {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "high",
            };
            Some(serde_json::json!({ "reasoning": { "effort": wire } }))
        }
        ProviderId::Anthropic | ProviderId::ZAiAnthropic => {
            let requested = match effort {
                ReasoningEffort::Low => 2_048_u32,
                ReasoningEffort::Medium => 8_192_u32,
                ReasoningEffort::High => 16_384_u32,
                ReasoningEffort::Max => 32_768_u32,
            };
            let budget = if model.limit.output > 2_048 {
                requested.min(model.limit.output.saturating_sub(1_024)).max(1_024)
            } else if model.limit.output > 1_024 {
                1_024
            } else {
                requested
            };
            Some(serde_json::json!({
                "thinking": {
                    "type": "enabled",
                    "budget_tokens": budget,
                }
            }))
        }
        ProviderId::OpenRouter => Some(serde_json::json!({
            "reasoning": { "effort": effort.as_str() }
        })),
        ProviderId::DeepSeek | ProviderId::ZAi => None,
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
    #[serde(default)]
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

impl LlmConfig {
    /// A Responses route may send private user content. Its destination must
    /// be explicitly selected even when reachable only through fallback.
    pub fn validate_endpoints(&self) -> Result<(), String> {
        for route in self.routing.values() {
            let mut current = Some(route);
            while let Some(entry) = current {
                if ProviderId::from_route_name(&entry.provider) == Some(ProviderId::Custom)
                    && !self
                        .providers
                        .get("custom")
                        .or_else(|| self.providers.get("openai-responses"))
                        .and_then(|p| p.base_url.as_deref())
                        .is_some_and(|v| !v.trim().is_empty())
                {
                    return Err("Custom Responses requires llm.providers.custom.baseUrl".into());
                }
                current = entry.fallback.as_deref();
            }
        }
        Ok(())
    }

    /// Enforce that background memory inference routes stay within the trusted
    /// provider boundary established by the chat route and `memoryInference.trustedProviders`.
    pub fn validate_memory_route_trust(&self) -> Result<(), String> {
        if !self.routing.contains_key(&TaskType::MemoryDream)
            && !self.routing.contains_key(&TaskType::MemoryLawyer)
        {
            return Ok(());
        }
        let chat = self
            .routing
            .get(&TaskType::Chat)
            .ok_or_else(|| "memory inference trust requires a chat route".to_string())?;
        let mut allowed = self
            .memory_inference
            .trusted_providers
            .iter()
            .map(|provider| provider.as_route_name().to_string())
            .collect::<std::collections::BTreeSet<_>>();
        allowed.insert(chat.provider.clone());

        for task in [TaskType::MemoryDream, TaskType::MemoryLawyer] {
            let route = self
                .routing
                .get(&task)
                .ok_or_else(|| format!("memory inference trust requires a {task:?} route"))?;
            validate_trusted_route_chain(task, route, &allowed)?;
        }
        Ok(())
    }
}

fn validate_trusted_route_chain(
    task: TaskType,
    route: &RouteConfig,
    allowed: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    if !allowed.contains(&route.provider) {
        return Err(format!(
            "{task:?} provider '{}' is outside the trusted memory inference boundary",
            route.provider
        ));
    }
    if let Some(fallback) = &route.fallback {
        validate_trusted_route_chain(task, fallback, allowed)?;
    }
    Ok(())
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
    /// OpenAI-compatible relay speaking the Responses API (`POST /responses`),
    /// e.g. the internal super-relay. Route name accepts both `custom` and the
    /// explicit `openai-responses`.
    #[serde(rename = "custom", alias = "openai-responses")]
    Custom,
}

impl ProviderId {
    pub const ALL: [ProviderId; 8] = [
        ProviderId::Codex,
        ProviderId::Anthropic,
        ProviderId::OpenAi,
        ProviderId::OpenRouter,
        ProviderId::DeepSeek,
        ProviderId::ZAi,
        ProviderId::ZAiAnthropic,
        ProviderId::Custom,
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
            Self::Custom => "custom",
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
            "custom" | "openai-responses" => Self::Custom,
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
            // The custom OpenAI-Responses relay. SUPER_RELAY_API_KEY is an
            // accepted alias (see `Self::api_key_env_var_aliases`).
            Self::Custom => "MIUMIU_CUSTOM_API_KEY",
        })
    }

    /// Additional environment variables accepted as a fallback for an API key
    /// when the primary `Self::api_key_env_var` is unset.
    pub fn api_key_env_var_aliases(self) -> &'static [&'static str] {
        match self {
            Self::Custom => &["SUPER_RELAY_API_KEY"],
            _ => &[],
        }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// The provider's raw usage sub-object, usage-related fields only. Request
    /// headers, `Authorization` / `Bearer` credentials are never passed in or
    /// stored here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_raw: Option<serde_json::Value>,
}

impl TokenUsage {
    /// Map an OpenAI **Responses API** `usage` object (already-parsed JSON)
    /// onto our extended [`TokenUsage`].
    ///
    /// Only usage-related sub-fields are read. `provider_raw` is a typed
    /// whitelist projection of exactly those fields — unknown siblings on the
    /// incoming object are dropped. This function receives *only* the `usage`
    /// object — never request headers — so `Authorization` / `Bearer`
    /// material cannot leak into the stored raw.
    pub fn from_openai_responses_usage(raw: &serde_json::Value) -> Self {
        let input_tokens = raw
            .get("input_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let output_tokens = raw
            .get("output_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let total_tokens = raw
            .get("total_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(input_tokens.saturating_add(output_tokens));

        let cached_input_tokens = raw
            .get("input_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .or_else(|| {
                raw.get("prompt_tokens_details")
                    .and_then(|details| details.get("cached_tokens"))
            })
            .and_then(serde_json::Value::as_u64);

        // Reasoning tokens may appear under output_tokens_details or top-level,
        // depending on the Responses API revision.
        let reasoning_tokens = raw
            .get("output_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(serde_json::Value::as_u64)
            .or_else(|| {
                raw.get("reasoning_tokens")
                    .and_then(serde_json::Value::as_u64)
            });

        // Whitelist projection: only usage-related scalar/detail fields are
        // echoed into `provider_raw`. Anything else on the incoming `usage`
        // object (unknown siblings, request fields, headers that somehow
        // leaked, model names beyond the wire) is deliberately dropped. The
        // input to this function is already the *usage* sub-object — never
        // request headers — so `Authorization` / `Bearer` material cannot
        // reach here, and the projection is defense-in-depth.
        let mut raw_projection = serde_json::Map::new();
        raw_projection.insert(
            "input_tokens".to_string(),
            serde_json::Value::from(input_tokens),
        );
        raw_projection.insert(
            "output_tokens".to_string(),
            serde_json::Value::from(output_tokens),
        );
        raw_projection.insert(
            "total_tokens".to_string(),
            serde_json::Value::from(total_tokens),
        );
        if let Some(cached) = cached_input_tokens {
            raw_projection.insert(
                "input_tokens_details".to_string(),
                serde_json::json!({ "cached_tokens": cached }),
            );
        }
        if let Some(reasoning) = reasoning_tokens {
            raw_projection.insert(
                "output_tokens_details".to_string(),
                serde_json::json!({ "reasoning_tokens": reasoning }),
            );
        }

        Self {
            input_tokens,
            output_tokens,
            total_tokens,
            cached_input_tokens,
            cache_write_tokens: None,
            reasoning_tokens,
            provider_raw: Some(serde_json::Value::Object(raw_projection)),
        }
    }
}

/// Cache hit/miss status, distinguishing "the provider did not report cache
/// usage" from a genuine miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheStatus {
    /// Provider explicitly reported a cache hit (cached input tokens > 0).
    Hit,
    /// Provider reported cache usage information and it was a miss (0).
    Miss,
    /// Provider did not return any cache usage information at all.
    NotReported,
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
#[derive(Debug, Clone, Default)]
pub struct AgentRunBudget {
    pub max_model_iterations: Option<std::num::NonZeroUsize>,
    pub max_total_tokens: Option<std::num::NonZeroU64>,
    pub max_duration: Option<std::time::Duration>,
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;

    fn test_model(provider: ProviderId, reasoning: bool, output: u32) -> ModelInfo {
        ModelInfo {
            id: "m1".to_string(),
            provider,
            name: "Model 1".to_string(),
            family: Some("test".to_string()),
            limit: ModelLimit {
                context: 128_000,
                output,
                input: None,
            },
            capabilities: Capabilities {
                tools: true,
                reasoning,
                attachment: true,
                modalities: Modalities {
                    input: vec![Modality::Text],
                    output: vec![Modality::Text],
                },
            },
            cost: None,
            status: ModelStatus::Active,
        }
    }

    #[test]
    fn reasoning_params_map_per_provider_and_skip_non_reasoning() {
        let non_reasoning = test_model(ProviderId::OpenAi, false, 16_384);
        assert_eq!(
            reasoning_additional_params(ProviderId::OpenAi, &non_reasoning, Some(ReasoningEffort::High)),
            None
        );

        let openai_r = test_model(ProviderId::OpenAi, true, 16_384);
        assert_eq!(
            reasoning_additional_params(ProviderId::OpenAi, &openai_r, Some(ReasoningEffort::Max)),
            Some(serde_json::json!({ "reasoning_effort": "high" }))
        );

        let codex_r = test_model(ProviderId::Codex, true, 16_384);
        assert_eq!(
            reasoning_additional_params(ProviderId::Codex, &codex_r, Some(ReasoningEffort::Medium)),
            Some(serde_json::json!({ "reasoning": { "effort": "medium" } }))
        );

        let anthropic_small = test_model(ProviderId::Anthropic, true, 8_192);
        assert_eq!(
            reasoning_additional_params(ProviderId::Anthropic, &anthropic_small, Some(ReasoningEffort::Max)),
            Some(serde_json::json!({ "thinking": { "type": "enabled", "budget_tokens": 7_168 } }))
        );

        let openrouter_r = test_model(ProviderId::OpenRouter, true, 16_384);
        assert_eq!(
            reasoning_additional_params(ProviderId::OpenRouter, &openrouter_r, Some(ReasoningEffort::Max)),
            Some(serde_json::json!({ "reasoning": { "effort": "max" } }))
        );

        let deepseek_r = test_model(ProviderId::DeepSeek, true, 16_384);
        assert_eq!(
            reasoning_additional_params(ProviderId::DeepSeek, &deepseek_r, Some(ReasoningEffort::High)),
            None
        );
    }
}
