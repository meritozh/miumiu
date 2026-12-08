use anyhow::Result;
use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};
use rig_core::client::CompletionClient;

#[cfg(feature = "provider-openai")]
use reqwest::header::{HeaderMap, HeaderValue};
#[cfg(feature = "provider-openai")]
use rig_core::providers::openai;
#[cfg(feature = "provider-openai")]
use rig_core::providers::openai::responses_api::ResponsesCompletionModel;

#[cfg(feature = "provider-anthropic")]
pub struct AnthropicAdapter;
#[cfg(feature = "provider-anthropic")]
impl ProviderModel for AnthropicAdapter {
    type Model = <rig_core::providers::anthropic::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::Anthropic;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        let builder = rig_core::providers::anthropic::Client::builder().api_key(api_key);
        let builder = match routed.provider.base_url.as_deref() {
            Some(base) => builder.base_url(base),
            None => builder,
        };
        Ok(builder
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build Anthropic client: {e}"))?
            .completion_model(&routed.route.model))
    }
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
pub struct OpenAiAdapter;
#[cfg(feature = "provider-openai")]
impl ProviderModel for OpenAiAdapter {
    type Model = ResponsesCompletionModel;
    const ID: ProviderId = ProviderId::OpenAi;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        let mut headers = HeaderMap::new();
        if let Some(session_id) = resolve_session_id(routed) {
            let value = HeaderValue::from_str(&session_id)
                .map_err(|error| anyhow::anyhow!("invalid x-session-id value: {error}"))?;
            headers.insert("x-session-id", value);
        }
        let mut builder = openai::Client::builder()
            .api_key(api_key)
            .http_headers(headers);
        if let Some(base) = routed
            .provider
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            builder = builder.base_url(base);
        }
        let client = builder
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build OpenAI Responses client: {e}"))?;
        Ok(ResponsesCompletionModel::new(
            client,
            routed.route.model.clone(),
        ))
    }
}

#[cfg(feature = "provider-codex")]
pub struct CodexAdapter;
#[cfg(feature = "provider-codex")]
impl ProviderModel for CodexAdapter {
    type Model = <rig_core::providers::chatgpt::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::Codex;
    fn model(&self, routed: &RoutedModel, _key: &str) -> Result<Self::Model> {
        use rig_core::providers::chatgpt;
        let credentials = plugin_config::codex::credentials()?;
        let mut builder = chatgpt::Client::builder()
            .api_key(chatgpt::ChatGPTAuth::AccessToken {
                access_token: credentials.access_token().to_string(),
                account_id: credentials.account_id().map(str::to_owned),
            })
            .default_instructions("")
            .originator("miumiu")
            .user_agent(format!("miumiu/{}", env!("CARGO_PKG_VERSION")));
        if let Some(base) = routed.provider.base_url.as_deref() {
            builder = builder.base_url(base);
        }
        Ok(builder
            .build()
            .map_err(|error| anyhow::anyhow!("failed to build Codex Responses client: {error}"))?
            .completion_model(&routed.route.model))
    }
}
