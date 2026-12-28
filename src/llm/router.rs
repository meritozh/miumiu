//! Provider selection for frozen sessions and trusted maintenance calls.
//! Only the kernel advances a turn. A failed request is never replayed here.
mod session;

use super::{
    providers::ConnectModel,
    registry::{Registry, RoutedModel},
    types::{AssistantMessage, ChatRequest, ProviderId, TaskType},
};
use anyhow::Context;
use miumiu_contracts::model::{ModelClient, ModelRequest};
use std::{collections::HashMap, sync::Arc};

pub struct LlmRouter {
    registry: Arc<Registry>,
    providers: HashMap<ProviderId, ConnectModel>,
}

impl LlmRouter {
    pub fn new(
        registry: Arc<Registry>,
        providers: impl IntoIterator<Item = (ProviderId, ConnectModel)>,
    ) -> Self {
        Self {
            registry,
            providers: providers.into_iter().collect(),
        }
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    pub fn has_provider(&self, provider: ProviderId) -> bool {
        self.providers.contains_key(&provider)
    }

    fn connect(&self, route: &RoutedModel, task: TaskType) -> anyhow::Result<Arc<dyn ModelClient>> {
        let connect = self
            .providers
            .get(&route.provider.id)
            .context("model adapter unavailable")?;
        connect(route, extract_api_key(route, task)?)
    }

    /// Resolve the destination and its trust together. Upkeep owns backoff
    /// and will resolve fresh settings on its next tick.
    pub(crate) async fn trusted_completion(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<Option<AssistantMessage>> {
        let task = request.task_type;
        let (route, trusted) = self.registry.resolve_with_trust(task, None)?;
        if !trusted {
            return Ok(None);
        }
        let client = self.connect(&route, task)?;
        let request = ModelRequest::from_chat_request(&request, &route)?;
        Ok(Some(
            client.complete(request).await?.into_assistant_message(),
        ))
    }
}

fn extract_api_key(routed: &RoutedModel, task: TaskType) -> anyhow::Result<&str> {
    if routed.provider.id.uses_subscription() {
        if routed.provider.is_authenticated() {
            return Ok("");
        }
        return Err(anyhow::anyhow!(
            "provider {} is not logged in with ChatGPT for task {task:?} — run `codex login`",
            routed.provider.id,
        ));
    }
    Ok(routed
        .provider
        .api_key
        .as_ref()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "provider {} has no API key for task {task:?} — set providers.{}.apiKey \
                 in config or export {}",
                routed.provider.id,
                routed.provider.id.as_route_name(),
                routed
                    .provider
                    .id
                    .api_key_env_var()
                    .unwrap_or("the provider API key"),
            )
        })?
        .expose())
}
