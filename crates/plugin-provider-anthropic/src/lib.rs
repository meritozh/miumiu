//! Anthropic provider wrapper.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::anthropic;

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<anthropic::Client> {
    let mut builder = anthropic::Client::builder().api_key(api_key);
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build Anthropic client: {e}"))
}

/// Single-shot completion (no tool loop). Used by MemoryDream/MemoryLawyer via
/// `LlmRouterTrait::chat`.
use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};

pub struct AnthropicAdapter;
impl ProviderModel for AnthropicAdapter {
    type Model = <anthropic::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::Anthropic;
    fn model(&self, route: &RoutedModel<'_>, key: &str) -> Result<Self::Model> {
        Ok(build_client(route, key)?.completion_model(&route.route.model))
    }
}
