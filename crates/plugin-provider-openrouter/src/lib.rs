//! OpenRouter provider wrapper. OpenAI-compatible `/v1/chat/completions` with
//! the OpenRouter base URL as default.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::openai;

const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<openai::CompletionsClient> {
    let base = routed
        .provider
        .base_url
        .as_deref()
        .unwrap_or(OPENROUTER_DEFAULT_BASE_URL);
    openai::CompletionsClient::builder()
        .api_key(api_key)
        .base_url(base)
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build OpenRouter client: {e}"))
}

use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};

pub struct OpenRouterAdapter;
impl ProviderModel for OpenRouterAdapter {
    type Model = <openai::CompletionsClient as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::OpenRouter;
    fn model(&self, route: &RoutedModel<'_>, key: &str) -> Result<Self::Model> {
        Ok(build_client(route, key)?.completion_model(&route.route.model))
    }
}
