use anyhow::Result;
use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};
use rig_core::client::CompletionClient;

#[cfg(any(feature = "provider-openai", feature = "provider-openrouter"))]
use rig_core::providers::openai;
#[cfg(any(feature = "provider-zai", feature = "provider-zai-anthropic"))]
use rig_core::providers::zai;

#[cfg(feature = "provider-anthropic")]
pub struct AnthropicAdapter;
#[cfg(feature = "provider-anthropic")]
impl ProviderModel for AnthropicAdapter {
    type Model = <rig_core::providers::anthropic::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::Anthropic;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        let mut builder = rig_core::providers::anthropic::Client::builder().api_key(api_key);
        if let Some(base) = routed.provider.base_url.as_deref() {
            builder = builder.base_url(base);
        }
        Ok(builder
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build Anthropic client: {e}"))?
            .completion_model(&routed.route.model))
    }
}

#[cfg(feature = "provider-openai")]
pub struct OpenAiAdapter;
#[cfg(feature = "provider-openai")]
impl ProviderModel for OpenAiAdapter {
    type Model = <openai::CompletionsClient as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::OpenAi;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        let mut builder = openai::CompletionsClient::builder().api_key(api_key);
        if let Some(base) = routed.provider.base_url.as_deref() {
            builder = builder.base_url(base);
        }
        Ok(builder
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build OpenAI client: {e}"))?
            .completion_model(&routed.route.model))
    }
}

#[cfg(feature = "provider-openrouter")]
pub struct OpenRouterAdapter;
#[cfg(feature = "provider-openrouter")]
impl ProviderModel for OpenRouterAdapter {
    type Model = <openai::CompletionsClient as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::OpenRouter;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
        let base = routed
            .provider
            .base_url
            .as_deref()
            .unwrap_or(OPENROUTER_DEFAULT_BASE_URL);
        Ok(openai::CompletionsClient::builder()
            .api_key(api_key)
            .base_url(base)
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build OpenRouter client: {e}"))?
            .completion_model(&routed.route.model))
    }
}

#[cfg(feature = "provider-deepseek")]
pub struct DeepSeekAdapter;
#[cfg(feature = "provider-deepseek")]
impl ProviderModel for DeepSeekAdapter {
    type Model = <rig_core::providers::deepseek::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::DeepSeek;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        let mut builder = rig_core::providers::deepseek::Client::builder().api_key(api_key);
        if let Some(base) = routed.provider.base_url.as_deref() {
            builder = builder.base_url(base);
        }
        Ok(builder
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build DeepSeek client: {e}"))?
            .completion_model(&routed.route.model))
    }
}

#[cfg(feature = "provider-zai")]
pub struct ZAiAdapter;
#[cfg(feature = "provider-zai")]
impl ProviderModel for ZAiAdapter {
    type Model = <zai::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::ZAi;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        let http_client = rig_core::http_client::ReqwestClient::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(std::time::Duration::from_secs(30))
            .build()?;
        let mut builder = zai::Client::builder()
            .api_key(api_key)
            .http_client(http_client);
        if let Some(base) = routed.provider.base_url.as_deref() {
            builder = builder.base_url(base);
        }
        Ok(builder
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build z.ai client: {e}"))?
            .completion_model(&routed.route.model))
    }
}

#[cfg(feature = "provider-zai-anthropic")]
pub struct ZAiAnthropicAdapter;
#[cfg(feature = "provider-zai-anthropic")]
impl ProviderModel for ZAiAnthropicAdapter {
    type Model = <zai::AnthropicClient as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::ZAiAnthropic;
    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
        let mut builder = zai::AnthropicClient::builder().api_key(api_key);
        if let Some(base) = routed.provider.base_url.as_deref() {
            builder = builder.base_url(base);
        }
        Ok(builder
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build z.ai Anthropic-compat client: {e}"))?
            .completion_model(&routed.route.model))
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
