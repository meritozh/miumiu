//! DeepSeek provider wrapper.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::deepseek;

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<deepseek::Client> {
    let mut builder = deepseek::Client::builder().api_key(api_key);
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build DeepSeek client: {e}"))
}

use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};

pub struct DeepSeekAdapter;
impl ProviderModel for DeepSeekAdapter {
    type Model = <deepseek::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::DeepSeek;
    fn model(&self, route: &RoutedModel<'_>, key: &str) -> Result<Self::Model> {
        Ok(build_client(route, key)?.completion_model(&route.route.model))
    }
}
