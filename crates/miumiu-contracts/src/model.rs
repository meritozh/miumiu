use crate::llm::{AssistantMessage, ChatRequest, ModelInfo, ProviderId, RouteConfig, SecretString};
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

#[derive(Debug)]
pub struct RoutedModel<'a> {
    pub provider: &'a ProviderEntry,
    pub model: &'a ResolvedModel,
    /// Owned (not borrowed) so it can outlive the routing read-lock guard.
    /// `RouteConfig` is two `String`s — cheap to clone.
    pub route: RouteConfig,
}

/// Builds a model for the authenticated route. The provider owns the wire implementation.
pub trait ProviderModel: Send + Sync + 'static {
    type Model: Send + Sync + 'static;
    const ID: ProviderId;
    fn model(&self, route: &RoutedModel<'_>, key: &str) -> anyhow::Result<Self::Model>;
}

/// Single model completion, including configured route and fallback policy.
#[async_trait::async_trait]
pub trait ModelCompletion: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
}

pub const MODEL: nucleus_core::ServiceKey<dyn ModelCompletion> =
    nucleus_core::ServiceKey::new("miumiu/model");
