use anyhow::Result;
use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};
use rig_core::client::CompletionClient;

#[cfg(any(feature = "provider-openai", feature = "provider-openrouter"))]
use rig_core::providers::openai;
#[cfg(any(feature = "provider-zai", feature = "provider-zai-anthropic"))]
use rig_core::providers::zai;

macro_rules! provider_adapter {
    ($feature:literal, $adapter:ident, $client:ty, $id:expr, $label:literal, $default_base:expr) => {
        #[cfg(feature = $feature)]
        pub struct $adapter;
        #[cfg(feature = $feature)]
        impl ProviderModel for $adapter {
            type Model = <$client as CompletionClient>::CompletionModel;
            const ID: ProviderId = $id;
            fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Self::Model> {
                let builder = <$client>::builder().api_key(api_key);
                let builder = match routed.provider.base_url.as_deref().or($default_base) {
                    Some(base) => builder.base_url(base),
                    None => builder,
                };
                Ok(builder
                    .build()
                    .map_err(|e| anyhow::anyhow!(concat!("failed to build ", $label, " client: {}"), e))?
                    .completion_model(&routed.route.model))
            }
        }
    };
}

provider_adapter!(
    "provider-anthropic",
    AnthropicAdapter,
    rig_core::providers::anthropic::Client,
    ProviderId::Anthropic,
    "Anthropic",
    None::<&str>
);
provider_adapter!(
    "provider-openai",
    OpenAiAdapter,
    openai::CompletionsClient,
    ProviderId::OpenAi,
    "OpenAI",
    None::<&str>
);
provider_adapter!(
    "provider-openrouter",
    OpenRouterAdapter,
    openai::CompletionsClient,
    ProviderId::OpenRouter,
    "OpenRouter",
    Some("https://openrouter.ai/api/v1")
);
provider_adapter!(
    "provider-deepseek",
    DeepSeekAdapter,
    rig_core::providers::deepseek::Client,
    ProviderId::DeepSeek,
    "DeepSeek",
    None::<&str>
);
provider_adapter!(
    "provider-zai-anthropic",
    ZAiAnthropicAdapter,
    zai::AnthropicClient,
    ProviderId::ZAiAnthropic,
    "z.ai Anthropic-compat",
    None::<&str>
);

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
