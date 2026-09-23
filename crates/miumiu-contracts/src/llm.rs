//! LLM domain contracts: traits, DTOs, and typed service keys.
//!
//! Shared types that break the agent<->llm module cycle live here.
//! Plugin crates (plugin-llm, plugin-provider-*, plugin-agents) depend
//! on these contracts rather than each other.

use nucleus_core::ServiceKey;

// --- Service keys ---

/// LLM registry: catalog + per-task routing resolution.
pub static LLM_REGISTRY: ServiceKey<dyn LlmRegistry> = ServiceKey::new("miumiu/llm-registry");

/// LLM adapter registry: provider adapter registration with generation RAII.
pub static LLM_ADAPTERS: ServiceKey<dyn LlmAdapterRegistry> =
    ServiceKey::new("miumiu/llm-adapters");

/// LLM router: route selection, retry, fallback, circuit breaking.
pub static LLM_ROUTER: ServiceKey<dyn LlmRouter> = ServiceKey::new("miumiu/llm-router");

// --- Traits ---

use async_trait::async_trait;

#[async_trait]
pub trait LlmRegistry: Send + Sync {
    // Placeholder — full API migrated from src/llm/registry.rs
}

#[async_trait]
pub trait LlmAdapterRegistry: Send + Sync {
    // Placeholder — full API migrated from src/llm/providers/mod.rs
}

#[async_trait]
pub trait LlmRouter: Send + Sync {
    // Placeholder — full API migrated from src/llm/router.rs
}

// --- Shared DTOs (break agent<->llm cycle) ---

use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::tools::{MemoryExposureContract, ToolEffectContract, ToolOutcome};

// ── Agent event & budget ─────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentEvent {
    TextDelta {
        delta: String,
    },
    /// Streamed reasoning/thinking text (providers that emit it). Surfaced so
    /// the TUI can render a thinking indicator; consumers that don't care can
    /// ignore it.
    Reasoning {
        delta: String,
    },
    /// Fired at the start of each model turn (before a completion request).
    TurnStart {
        turn: usize,
    },
    Progress {
        epoch: u64,
        model_iterations: u64,
        compacted_messages: u64,
        usage: TokenUsage,
    },
    ToolStart {
        tool_name: String,
        tool_call_id: String,
        arguments: serde_json::Value,
        effect_contract: ToolEffectContract,
        memory_exposure: MemoryExposureContract,
    },
    ToolEnd {
        tool_name: String,
        tool_call_id: String,
        result: String,
        success: bool,
        outcome: ToolOutcome,
        error: Option<String>,
    },
    Done {
        stop_reason: StopReason,
        usage: TokenUsage,
    },
    Error {
        message: String,
    },
}

/// Token usage for one agent turn. Mirrors rig's `Usage` shape closely enough
/// for our display and accounting needs without taking a dependency on its
/// exact type.
///
/// Extended (B1) with optional cache / reasoning detail. Every added field is
/// `#[serde(default)]`, so historical JSON carrying only `input_tokens` /
/// `output_tokens` / `total_tokens` still deserializes with the new fields at
/// `None`. `None` on the cache fields means "the provider did not report this",
/// which is intentionally distinct from `Some(0)` (a genuine miss).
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

/// Per-model, per-provider usage record. Combines token counts with the
/// model/provider identity and a cache status that survives serialization.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUsage {
    #[serde(default)]
    pub tokens: TokenUsage,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub provider_id: String,
    /// Distinguishes an explicit hit/miss from a provider that never reports
    /// cache usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_status: Option<CacheStatus>,
}

impl ModelUsage {
    /// Build a [`ModelUsage`] from an OpenAI Responses API `usage` object,
    /// deriving [`CacheStatus`] from whether `cached_tokens` was present.
    pub fn from_openai_responses_usage(
        raw: &serde_json::Value,
        model_id: impl Into<String>,
        provider_id: impl Into<String>,
    ) -> Self {
        let tokens = TokenUsage::from_openai_responses_usage(raw);
        let cache_status = match tokens.cached_input_tokens {
            None => Some(CacheStatus::NotReported),
            Some(0) => Some(CacheStatus::Miss),
            Some(_) => Some(CacheStatus::Hit),
        };
        Self {
            tokens,
            model_id: model_id.into(),
            provider_id: provider_id.into(),
            cache_status,
        }
    }
}

/// Provenance / quality marker for a token count, so a byte-based heuristic
/// can never be mistaken for a provider-reported truth (B5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// The provider API genuinely returned this count.
    ProviderReported,
    /// Counted with a real tokenizer.
    TokenizerCounted,
    /// Estimated from byte/character length (low quality).
    ByteEstimated,
    /// Other heuristic estimation.
    Heuristic,
}

/// A token count tagged with how it was derived and how much to trust it.
///
/// Estimates are kept separate from [`ModelUsage::tokens`]: a byte estimate
/// must never overwrite a provider-reported count.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageEstimate {
    pub tokens: u64,
    pub source: UsageSource,
    /// 0.0–1.0 confidence. Byte estimates are intentionally `< 0.5`.
    pub quality: f32,
    pub note: Option<String>,
}

impl UsageEstimate {
    /// Rough ~4-characters-per-token byte estimate. Always tagged
    /// [`UsageSource::ByteEstimated`] with low confidence so it cannot
    /// impersonate a provider-reported value.
    pub fn byte_estimated(text: &str) -> Self {
        Self {
            tokens: (text.len() as u64).div_ceil(4),
            source: UsageSource::ByteEstimated,
            quality: 0.3,
            note: Some("byte_estimate: ~4 chars/token".to_string()),
        }
    }

    /// Wrap a provider-reported count as a high-confidence estimate.
    pub fn provider_reported(tokens: u64) -> Self {
        Self {
            tokens,
            source: UsageSource::ProviderReported,
            quality: 1.0,
            note: None,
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
#[derive(Debug, Clone, Default)]
pub struct AgentRunBudget {
    pub max_model_iterations: Option<NonZeroUsize>,
    pub max_total_tokens: Option<NonZeroU64>,
    pub max_duration: Option<Duration>,
}

// ── Chat message types ────────────────────────────────────────────────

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

// ── Stop reason ──────────────────────────────────────────────────────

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

// ────────────────────────────────────────────────────────────────
// Moved from src/llm (Phase 2 — shared LLM config/routing/model data
// so plugin-config can depend on contracts instead of root package.)
// ────────────────────────────────────────────────────────────────
use std::collections::HashMap;

use serde::{Deserializer, Serializer};

/// API-key wrapper that refuses to print itself. Implements `Debug` and
/// `Display` as the literal `[redacted]` so a stray `tracing::debug!("{:?}",
/// config)` cannot leak the value into logs. Callers who genuinely need the
/// underlying string call `expose()`.
///
/// Lightweight in-house alternative to the `secrecy` crate — same intent, no
/// new dependency.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            f.write_str("SecretString(empty)")
        } else {
            f.write_str("SecretString([redacted])")
        }
    }
}

impl std::fmt::Display for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            f.write_str("")
        } else {
            f.write_str("[redacted]")
        }
    }
}

impl From<String> for SecretString {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for SecretString {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

// Round-trips as a plain string in JSON — the secrecy is in-process, not
// at-rest. The config file is already user-controlled and lives on disk.
impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(String::deserialize(d)?))
    }
}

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

pub fn load_llm_config(raw: &serde_json::Value) -> anyhow::Result<LlmConfig> {
    let llm = raw
        .get("llm")
        .ok_or_else(|| anyhow::anyhow!("Config missing 'llm' section"))?;

    // Back-compat migration: the standalone zai-anthropic transport was
    // replaced by the generic custom OpenAI-Responses provider. Rewrite the
    // raw JSON in memory so existing configs keep working without edits.
    let llm = migrate_zai_anthropic_to_custom(llm);

    let config: LlmConfig = serde_json::from_value(llm.clone())?;

    for task_type in REQUIRED_TASK_TYPES {
        if !config.routing.contains_key(&task_type) {
            let name = serde_json::to_value(task_type)?
                .as_str()
                .unwrap_or("unknown")
                .to_string();
            anyhow::bail!("Config llm.routing missing required task type: '{}'", name);
        }
    }

    Ok(config)
}

/// Rewrite legacy `zai-anthropic` provider references to `custom` in place on
/// a cloned JSON value. Safe no-op when neither appears.
fn migrate_zai_anthropic_to_custom(llm: &serde_json::Value) -> serde_json::Value {
    let mut llm = llm.clone();
    if let Some(providers) = llm.get_mut("providers").and_then(|v| v.as_object_mut()) {
        if let Some(legacy) = providers.remove("zai-anthropic") {
            // Keep an explicit user `custom` block when both exist.
            providers.entry("custom".to_string()).or_insert(legacy);
        }
    }
    if let Some(routing) = llm.get_mut("routing").and_then(|v| v.as_object_mut()) {
        for route in routing.values_mut() {
            if let Some(provider) = route.get("provider").and_then(|v| v.as_str()) {
                if provider == "zai-anthropic" {
                    if let Some(field) = route.get_mut("provider") {
                        *field = serde_json::Value::String("custom".to_string());
                    }
                }
            }
        }
    }
    llm
}

// ── Chat request / response wire types ─────────────────────────────────
// Moved from src/llm/types.rs (Phase 3a) so plugin-llm and the per-provider
// crates can name these without depending on the root package.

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
pub struct AssistantMessage {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub stop_reason: StopReason,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn routed(provider: &str, model: &str) -> serde_json::Value {
        serde_json::json!({ "provider": provider, "model": model })
    }

    fn llm_json(providers: serde_json::Value, routing: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "llm": { "providers": providers, "routing": routing } })
    }

    #[test]
    fn legacy_zai_anthropic_provider_block_migrates_to_custom() {
        let raw = llm_json(
            serde_json::json!({ "zai-anthropic": { "baseUrl": "https://example/v1" } }),
            serde_json::json!({
                "chat": routed("zai-anthropic", "glm-4.5"),
                "memory_dream": routed("zai-anthropic", "glm-4.5"),
                "memory_lawyer": routed("zai-anthropic", "glm-4.5"),
                "general": routed("anthropic", "claude-x"),
            }),
        );
        let cfg = load_llm_config(&raw).unwrap();
        assert!(cfg.providers.contains_key("custom"));
        assert!(!cfg.providers.contains_key("zai-anthropic"));
        assert_eq!(cfg.routing[&TaskType::Chat].provider, "custom");
        assert_eq!(cfg.routing[&TaskType::MemoryDream].provider, "custom");
        assert_eq!(cfg.routing[&TaskType::General].provider, "anthropic");
    }

    #[test]
    fn explicit_custom_block_wins_over_legacy() {
        let raw = llm_json(
            serde_json::json!({
                "zai-anthropic": { "baseUrl": "https://legacy/v1" },
                "custom": { "baseUrl": "https://preferred/v1" },
            }),
            serde_json::json!({
                "chat": routed("zai-anthropic", "glm-4.5"),
                "memory_dream": routed("custom", "ark/seed-evolving"),
                "memory_lawyer": routed("custom", "ark/seed-evolving"),
                "general": routed("custom", "ark/seed-evolving"),
            }),
        );
        let cfg = load_llm_config(&raw).unwrap();
        assert_eq!(
            cfg.providers["custom"].base_url.as_deref(),
            Some("https://preferred/v1")
        );
        assert_eq!(cfg.routing[&TaskType::Chat].provider, "custom");
    }

    #[test]
    fn provider_id_roundtrips_custom() {
        assert_eq!(ProviderId::Custom.as_route_name(), "custom");
        assert_eq!(
            ProviderId::from_route_name("custom"),
            Some(ProviderId::Custom)
        );
        assert_eq!(
            ProviderId::from_route_name("openai-responses"),
            Some(ProviderId::Custom)
        );
        assert!(ProviderId::ALL.contains(&ProviderId::Custom));
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    use serde_json::json;

    // ── B1: backward-compatible TokenUsage / ModelUsage ──────────────

    #[test]
    fn token_usage_backward_compatible_deserialization() {
        // Legacy JSON carrying only the original three fields.
        let old = json!({
            "input_tokens": 12,
            "output_tokens": 5,
            "total_tokens": 17
        });
        let usage: TokenUsage = serde_json::from_value(old).unwrap();
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.total_tokens, 17);
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.provider_raw, None);
    }

    #[test]
    fn token_usage_cache_not_reported_vs_miss_distinguishable() {
        let not_reported = ModelUsage {
            tokens: TokenUsage::default(),
            model_id: "m".into(),
            provider_id: "p".into(),
            cache_status: Some(CacheStatus::NotReported),
        };
        let miss = ModelUsage {
            tokens: TokenUsage::default(),
            model_id: "m".into(),
            provider_id: "p".into(),
            cache_status: Some(CacheStatus::Miss),
        };
        let a = serde_json::to_value(&not_reported).unwrap();
        let b = serde_json::to_value(&miss).unwrap();
        assert_ne!(a, b, "NotReported and Miss must serialize differently");
        assert_eq!(a["cache_status"], json!("not_reported"));
        assert_eq!(b["cache_status"], json!("miss"));
    }

    #[test]
    fn token_usage_cached_input_zero_vs_none_distinguishable() {
        let some_zero = TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            total_tokens: 12,
            cached_input_tokens: Some(0),
            ..Default::default()
        };
        let none = TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            total_tokens: 12,
            cached_input_tokens: None,
            ..Default::default()
        };
        assert_ne!(
            serde_json::to_value(&some_zero).unwrap(),
            serde_json::to_value(&none).unwrap(),
            "Some(0) and None must serialize differently"
        );
        // Round-trip preserves the distinction.
        let rt_some: TokenUsage =
            serde_json::from_value(serde_json::to_value(&some_zero).unwrap()).unwrap();
        let rt_none: TokenUsage =
            serde_json::from_value(serde_json::to_value(&none).unwrap()).unwrap();
        assert_eq!(rt_some.cached_input_tokens, Some(0));
        assert_eq!(rt_none.cached_input_tokens, None);
    }

    #[test]
    fn custom_provider_responses_api_usage_mapping() {
        // Mock OpenAI Responses API `usage` object with cached + reasoning.
        let raw = json!({
            "input_tokens": 100,
            "output_tokens": 30,
            "total_tokens": 130,
            "input_tokens_details": { "cached_tokens": 40 },
            "output_tokens_details": { "reasoning_tokens": 12 }
        });
        let mu = ModelUsage::from_openai_responses_usage(&raw, "gpt-x", "custom");
        assert_eq!(mu.tokens.input_tokens, 100);
        assert_eq!(mu.tokens.output_tokens, 30);
        assert_eq!(mu.tokens.total_tokens, 130);
        assert_eq!(mu.tokens.cached_input_tokens, Some(40));
        assert_eq!(mu.tokens.reasoning_tokens, Some(12));
        assert_eq!(mu.cache_status, Some(CacheStatus::Hit));
        assert_eq!(mu.model_id, "gpt-x");
        assert_eq!(mu.provider_id, "custom");
    }

    #[test]
    fn custom_provider_responses_api_missing_cache_field_is_not_reported() {
        // Older Responses API revision that omits input_tokens_details entirely.
        let raw = json!({
            "input_tokens": 100,
            "output_tokens": 30,
            "total_tokens": 130
        });
        let mu = ModelUsage::from_openai_responses_usage(&raw, "gpt-x", "custom");
        assert_eq!(mu.tokens.cached_input_tokens, None);
        assert_eq!(mu.cache_status, Some(CacheStatus::NotReported));
    }

    #[test]
    fn custom_provider_usage_no_credentials_in_raw() {
        let raw = json!({
            "input_tokens": 100,
            "output_tokens": 30,
            "input_tokens_details": { "cached_tokens": 40 }
        });
        let tokens = TokenUsage::from_openai_responses_usage(&raw);
        let stored = tokens.provider_raw.expect("provider_raw present");
        let text = serde_json::to_string(&stored).unwrap();
        for banned in ["authorization", "bearer", "api_key", "apikey", "x-api-key"] {
            assert!(
                !text.to_lowercase().contains(banned),
                "provider_raw leaked credential-ish field: {banned}"
            );
        }
        assert!(stored.get("headers").is_none());
        assert!(stored.get("input_tokens").is_some());
    }

    #[test]
    fn provider_raw_is_whitelisted_projection_only() {
        // A usage object that carries junk siblings alongside the real fields.
        let raw = json!({
            "input_tokens": 100,
            "output_tokens": 30,
            "total_tokens": 130,
            "input_tokens_details": { "cached_tokens": 40, "bogus_detail": "drop me" },
            "output_tokens_details": { "reasoning_tokens": 12 },
            "model": "gpt-x",
            "id": "resp_123",
            "some_request_field": "leak",
            "authorization": "Bearer should_never_appear"
        });
        let tokens = TokenUsage::from_openai_responses_usage(&raw);
        let stored = tokens.provider_raw.expect("provider_raw present");

        // Whitelisted scalar fields survive.
        assert_eq!(stored["input_tokens"], json!(100));
        assert_eq!(stored["output_tokens"], json!(30));
        assert_eq!(stored["total_tokens"], json!(130));
        assert_eq!(stored["input_tokens_details"]["cached_tokens"], json!(40));
        assert_eq!(
            stored["output_tokens_details"]["reasoning_tokens"],
            json!(12)
        );

        // Everything else is projected away.
        assert!(stored.get("model").is_none());
        assert!(stored.get("id").is_none());
        assert!(stored.get("some_request_field").is_none());
        assert!(stored.get("authorization").is_none());
        assert!(stored["input_tokens_details"].get("bogus_detail").is_none());
    }

    #[test]
    fn model_usage_preserves_provider_id_and_model_id() {
        let mu = ModelUsage {
            tokens: TokenUsage {
                input_tokens: 1,
                output_tokens: 2,
                total_tokens: 3,
                ..Default::default()
            },
            model_id: "claude-demo".into(),
            provider_id: "anthropic".into(),
            cache_status: Some(CacheStatus::Miss),
        };
        let rt: ModelUsage = serde_json::from_value(serde_json::to_value(&mu).unwrap()).unwrap();
        assert_eq!(rt.model_id, "claude-demo");
        assert_eq!(rt.provider_id, "anthropic");
        assert_eq!(rt.tokens.input_tokens, 1);
        assert_eq!(rt.cache_status, Some(CacheStatus::Miss));
    }

    // ── B5: usage estimate quality markers ────────────────────────────

    #[test]
    fn usage_estimate_byte_estimated_marked() {
        let est = UsageEstimate::byte_estimated("hello world, this is some text");
        assert_eq!(est.source, UsageSource::ByteEstimated);
        assert!(est.quality < 0.5, "byte estimate must be low quality");
        assert!(est.tokens > 0);
    }

    #[test]
    fn usage_estimate_provider_reported_independent() {
        let provider = UsageEstimate::provider_reported(123);
        let byte = UsageEstimate::byte_estimated("abcdefgh");
        assert_eq!(provider.source, UsageSource::ProviderReported);
        assert_eq!(provider.tokens, 123);
        assert_eq!(byte.source, UsageSource::ByteEstimated);
        assert_ne!(byte.source, provider.source);

        // A provider ModelUsage keeps its count; the separate byte estimate
        // does not overwrite it.
        let mu = ModelUsage {
            tokens: TokenUsage {
                input_tokens: provider.tokens,
                output_tokens: 0,
                total_tokens: provider.tokens,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(mu.tokens.input_tokens, 123);
        assert_eq!(byte.tokens, 2);
        assert_eq!(
            mu.tokens.input_tokens, 123,
            "byte estimate must not overwrite truth"
        );
    }

    #[test]
    fn usage_estimate_quality_range() {
        for est in [
            UsageEstimate::byte_estimated("x"),
            UsageEstimate::provider_reported(1),
        ] {
            assert!(est.quality >= 0.0 && est.quality <= 1.0);
        }
    }

    #[test]
    fn no_byte_estimate_impersonates_provider() {
        let byte = UsageEstimate::byte_estimated("some arbitrary text");
        assert_ne!(byte.source, UsageSource::ProviderReported);
        assert!(byte.quality < 0.5);
        // A default ModelUsage (no provider truth yet) stays zeroed; the
        // estimate never seeds it as if it were reported truth.
        let mu = ModelUsage::default();
        assert_eq!(mu.tokens.input_tokens, 0);
        assert_eq!(mu.tokens.output_tokens, 0);
    }
}
