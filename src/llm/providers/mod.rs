pub mod agent_loop;
pub mod anthropic;
#[cfg(test)]
pub mod mock;
pub mod openai_responses;
pub(crate) mod sse;
use crate::llm::registry::RoutedModel;
use crate::llm::types::ProviderId;
use anyhow::Result;
use miumiu_contracts::model::ModelClient;
use std::sync::Arc;

/// Builds the wire client for one authenticated route. The router calls it on every
/// attempt, so the client always reflects the current route and credentials.
pub type ConnectModel =
    Arc<dyn Fn(&RoutedModel, &str) -> Result<Arc<dyn ModelClient>> + Send + Sync>;

#[cfg(feature = "provider-anthropic")]
fn connect_anthropic(routed: &RoutedModel, api_key: &str) -> Result<Arc<dyn ModelClient>> {
    let model = anthropic::AnthropicModel::new(
        routed.provider.base_url.as_deref(),
        api_key.to_owned(),
        routed.route.model.clone(),
        routed.provider.session_id.clone(),
    )?;
    Ok(Arc::new(model))
}

#[cfg(feature = "provider-openai")]
const SESSION_ID_ENV: &str = "MIUMIU_CUSTOM_SESSION_ID";

#[cfg(feature = "provider-openai")]
fn resolve_session_id(routed: &RoutedModel) -> Option<String> {
    let from_config = routed
        .provider
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if from_config.is_some() {
        return from_config;
    }
    std::env::var(SESSION_ID_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(feature = "provider-openai")]
fn connect_openai(routed: &RoutedModel, api_key: &str) -> Result<Arc<dyn ModelClient>> {
    let model = openai_responses::OpenAiResponsesModel::openai(
        routed.provider.base_url.as_deref(),
        api_key.to_owned(),
        routed.route.model.clone(),
        resolve_session_id(routed),
    )?;
    Ok(Arc::new(model))
}

/// Reads the subscription credentials on every connect, so each attempt uses the
/// current `codex login`.
#[cfg(feature = "provider-codex")]
fn connect_codex(routed: &RoutedModel, _key: &str) -> Result<Arc<dyn ModelClient>> {
    let credentials = plugin_config::codex::credentials()?;
    let model = openai_responses::OpenAiResponsesModel::codex(
        routed.provider.base_url.as_deref(),
        credentials.access_token().to_string(),
        credentials.account_id().map(str::to_owned),
        routed.route.model.clone(),
    )?;
    Ok(Arc::new(model))
}

/// One compiled provider: its id and the function that connects a route to its wire client.
pub struct ProviderSpec {
    pub id: ProviderId,
    pub connect: fn(&RoutedModel, &str) -> Result<Arc<dyn ModelClient>>,
}

impl ProviderSpec {
    /// The entry a router mounts for this provider.
    pub fn mount(&self) -> (ProviderId, ConnectModel) {
        (self.id, Arc::new(self.connect))
    }
}

macro_rules! provider_table {
    ($(($feature:literal, $id:ident, $connect:ident)),+ $(,)?) => {
        pub const PROVIDERS: &[ProviderSpec] = &[
            $(
                #[cfg(feature = $feature)]
                ProviderSpec {
                    id: ProviderId::$id,
                    connect: $connect,
                },
            )+
        ];
        pub const COMPILED_PROVIDERS: &[ProviderId] = &[
            $(
                #[cfg(feature = $feature)]
                ProviderId::$id,
            )+
        ];
    }
}

provider_table!(
    ("provider-codex", Codex, connect_codex),
    ("provider-anthropic", Anthropic, connect_anthropic),
    ("provider-openai", OpenAi, connect_openai),
);
