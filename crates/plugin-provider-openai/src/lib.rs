//! OpenAI provider wrapper. Uses rig's `CompletionsClient` (Chat Completions
//! endpoint) for broadest compatibility.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::openai;

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<openai::CompletionsClient> {
    let mut builder = openai::CompletionsClient::builder().api_key(api_key);
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build OpenAI client: {e}"))
}

use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};

pub struct OpenAiAdapter;
impl ProviderModel for OpenAiAdapter {
    type Model = <openai::CompletionsClient as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::OpenAi;
    fn model(&self, route: &RoutedModel<'_>, key: &str) -> Result<Self::Model> {
        Ok(build_client(route, key)?.completion_model(&route.route.model))
    }
}
