//! z.ai OpenAI-compatible provider wrapper.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::zai;
use std::time::Duration;

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<zai::Client> {
    let http_client = rig_core::http_client::ReqwestClient::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?;
    let mut builder = zai::Client::builder()
        .api_key(api_key)
        .http_client(http_client);
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build z.ai client: {e}"))
}

use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};

pub struct ZAiAdapter;
impl ProviderModel for ZAiAdapter {
    type Model = <zai::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::ZAi;
    fn model(&self, route: &RoutedModel<'_>, key: &str) -> Result<Self::Model> {
        Ok(build_client(route, key)?.completion_model(&route.route.model))
    }
}
