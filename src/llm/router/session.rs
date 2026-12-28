//! A kernel generation is one request to the model frozen at open. Never
//! enter the legacy agent loop or replay a generation on a fallback route.
use super::{extract_api_key, LlmRouter, ProviderId, Registry, RoutedModel, TaskType};
use crate::llm::{types::ReasoningEffort, window::WindowBudget};
use anyhow::{ensure, Context};
use futures::StreamExt;
use miumiu_contracts::model::{
    ModelClient, ModelError, ModelRequest, ModelResponse, ModelStream, ModelStreamEvent,
};
use miumiu_core::session::{self, Model};
use std::sync::Arc;

fn effort(value: ReasoningEffort) -> session::ReasoningEffort {
    match value {
        ReasoningEffort::Low => session::ReasoningEffort::Low,
        ReasoningEffort::Medium => session::ReasoningEffort::Medium,
        ReasoningEffort::High => session::ReasoningEffort::High,
        ReasoningEffort::Max => session::ReasoningEffort::Max,
    }
}

struct Route {
    routed: RoutedModel,
    model: Model,
    budget: WindowBudget,
    trusted: bool,
}

impl Route {
    fn resolve(registry: &Registry, pinned: Option<(ProviderId, &str)>) -> anyhow::Result<Self> {
        let (routed, trusted) = registry.resolve_with_trust(TaskType::Chat, pinned)?;
        let info = &routed.model.info;
        let limit = &info.limit;
        let budget = WindowBudget::resolve(limit.context, limit.input, limit.output, None)?;
        ensure!(
            info.capabilities.reasoning || routed.route.reasoning_effort.is_none(),
            "model does not support the requested reasoning effort"
        );
        // Model names can overlap across providers. Bind endpoint and wire
        // behavior too, without persisting URLs, credentials or headers.
        let stamp = blake3::hash(&serde_json::to_vec(&(
            &routed.provider.base_url,
            &routed.provider.session_id,
            limit,
            &info.capabilities,
            trusted,
        ))?);
        let scope = if pinned.is_some() { "pinned" } else { "chat" };
        let provider = routed.provider.id.as_route_name();
        let model = Model {
            id: format!("{scope}/{provider}/{stamp}/{}", routed.route.model),
            reasoning_effort: routed.route.reasoning_effort.map(effort),
        };
        Ok(Self {
            routed,
            model,
            budget,
            trusted,
        })
    }

    fn current(registry: &Registry, frozen: &Model) -> anyhow::Result<Self> {
        // Only the provider adapter interprets this durable id. Preserve
        // slashes in arbitrary user-defined upstream model names.
        let pinned = match frozen.id.strip_prefix("pinned/") {
            Some(rest) => {
                let (provider, rest) = rest.split_once('/').context("missing provider")?;
                let provider = ProviderId::from_route_name(provider).context("unknown provider")?;
                let (_, name) = rest.split_once('/').context("missing model")?;
                Some((provider, name))
            }
            None => None,
        };
        let route = Self::resolve(registry, pinned)?;
        ensure!(
            route.model == *frozen,
            "model route changed; open or fork a session"
        );
        Ok(route)
    }
}

struct Dispatch {
    client: Arc<dyn ModelClient>,
    request: ModelRequest,
    registry: Arc<Registry>,
    frozen: Model,
}

fn invalid(error: anyhow::Error) -> ModelError {
    ModelError::InvalidRequest(error.to_string())
}

impl LlmRouter {
    /// Resolve the default chat route or an explicit profile pin at open.
    /// The returned id is opaque to the kernel and survives daemon restart.
    pub fn session_model(&self, pinned: Option<(ProviderId, &str)>) -> anyhow::Result<Model> {
        Ok(self.session_binding(pinned)?.0)
    }

    /// The trust bit is part of the opaque binding. Even a pinned model
    /// must refuse a frozen card if a settings change revokes that trust.
    pub fn session_binding(
        &self,
        pinned: Option<(ProviderId, &str)>,
    ) -> anyhow::Result<(Model, bool)> {
        let route = Route::resolve(&self.registry, pinned)?;
        ensure!(
            self.has_provider(route.routed.provider.id) && route.routed.provider.is_authenticated(),
            "model adapter or credentials unavailable"
        );
        Ok((route.model, route.trusted))
    }

    /// A maintenance request is sent once, to the same destination whose
    /// complete provider chain passed the registry trust check. The worker
    /// owns backoff and will resolve fresh settings on its next tick.
    pub(crate) async fn trusted_completion(
        &self,
        request: super::ChatRequest,
    ) -> anyhow::Result<Option<super::AssistantMessage>> {
        let task = request.task_type;
        let (route, trusted) = self.registry.resolve_with_trust(task, None)?;
        if !trusted {
            return Ok(None);
        }
        let key = extract_api_key(&route, task)?;
        let connect = self
            .providers
            .get(&route.provider.id)
            .context("model adapter unavailable")?;
        super::complete_chat(connect, &route, &key, request)
            .await
            .map(Some)
    }

    /// Supply this lookup to Drivers.input_tokens before reserving a call.
    pub fn input_tokens(&self, model: &Model) -> anyhow::Result<usize> {
        Ok(Route::current(&self.registry, model)?.budget.input_tokens)
    }

    fn dispatch(&self, mut request: ModelRequest) -> anyhow::Result<Dispatch> {
        let frozen = Model {
            id: std::mem::take(&mut request.model),
            reasoning_effort: request.reasoning_effort.map(effort),
        };
        let Route { routed, budget, .. } = Route::current(&self.registry, &frozen)?;
        let connect = self
            .providers
            .get(&routed.provider.id)
            .context("model adapter unavailable")?;
        let key = extract_api_key(&routed, TaskType::Chat)?;
        let client = connect(&routed, &key)?;
        let output = routed.model.info.limit.output;
        let cap = budget.output_tokens as u64;
        request.model = routed.route.model;
        request.supports_reasoning = routed.model.info.capabilities.reasoning;
        request.model_output_limit = (output > 0).then_some(output);
        request.max_tokens = Some(request.max_tokens.unwrap_or(cap).min(cap));
        Ok(Dispatch {
            client,
            request,
            registry: self.registry.clone(),
            frozen,
        })
    }
}

#[async_trait::async_trait]
impl ModelClient for LlmRouter {
    fn model_id(&self) -> &str {
        // A router has no implicit model. Every request must name a binding.
        "session-router"
    }

    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        let call = self.dispatch(request).map_err(invalid)?;
        let response = call.client.complete(call.request).await?;
        Route::current(&call.registry, &call.frozen).map_err(invalid)?;
        Ok(response)
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
        let call = self.dispatch(request).map_err(invalid)?;
        let stream = call.client.stream(call.request).await?;
        Ok(Box::pin(stream.map(move |event| {
            if matches!(event, Ok(ModelStreamEvent::Completed(_))) {
                Route::current(&call.registry, &call.frozen).map_err(invalid)?;
            }
            event
        })))
    }
}

#[cfg(test)]
mod tests;
