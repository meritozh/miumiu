pub mod anthropic;
#[cfg(test)]
pub mod mock;
pub mod openai_responses;
pub(crate) mod sse;
#[cfg(test)]
pub(crate) mod wire;

use super::{magpie::Endpoint, registry::RoutedModel};
use anyhow::Result;
use miumiu_core::{llm::Wire, model::ModelClient};
use std::sync::Arc;

pub type ConnectModel = Arc<dyn Fn(&RoutedModel) -> Result<Arc<dyn ModelClient>> + Send + Sync>;

pub fn connect(routed: &RoutedModel) -> Result<Arc<dyn ModelClient>> {
    let gateway = &routed.gateway;
    let id = routed.model.id.clone();
    Ok(match routed.model.wire {
        Wire::Messages => Arc::new(anthropic::AnthropicModel::new(
            gateway.endpoint(Endpoint::Messages),
            gateway.bearer(),
            id,
        )?),
        Wire::Responses => Arc::new(openai_responses::OpenAiResponsesModel::new(
            gateway.endpoint(Endpoint::Responses),
            gateway.bearer(),
            id,
        )?),
    })
}
