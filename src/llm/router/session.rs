//! A generation uses the exact model frozen when the session opened.
use super::{LlmRouter, Registry};
use crate::llm::window::WindowBudget;
use crate::llm::{registry::RoutedModel, types::TaskType};
use anyhow::{ensure, Context};
use futures::StreamExt;
use miumiu_core::model::{
    ModelClient, ModelError, ModelRequest, ModelResponse, ModelStream, ModelStreamEvent,
};
use miumiu_core::session::Model;
use std::sync::Arc;

struct Route {
    routed: RoutedModel,
    model: Model,
    budget: WindowBudget,
    trusted: bool,
}

impl Route {
    fn resolve(registry: &Registry, pinned: Option<&str>) -> anyhow::Result<Self> {
        let (routed, trusted) = match pinned {
            Some(id) => registry.resolve_pinned(id)?,
            None => registry.resolve(TaskType::Chat)?,
        };
        let info = &routed.model;
        let limit = &info.limit;
        let budget = WindowBudget::resolve(limit.context, limit.input, limit.output)?;
        ensure!(
            info.effort_for(routed.route.reasoning_effort) == routed.route.reasoning_effort,
            "model does not support the requested reasoning effort"
        );
        // A local Magpie port change or limit correction preserves an open session;
        // moving to another gateway destination, upstream owner, wire, or trust boundary does not.
        let stamp = blake3::hash(&serde_json::to_vec(&(
            routed.gateway.url.session_identity(),
            info.owner.as_str(),
            info.wire,
            trusted,
        ))?);
        let scope = if pinned.is_some() { "pinned" } else { "chat" };
        let model = Model {
            id: format!("{scope}/{stamp}/{}", routed.route.model),
            reasoning_effort: routed.route.reasoning_effort,
        };
        Ok(Self {
            routed,
            model,
            budget,
            trusted,
        })
    }

    fn current(registry: &Registry, frozen: &Model) -> anyhow::Result<Self> {
        // Only the router interprets this durable id. Preserve
        // slashes in arbitrary user-defined upstream model names.
        let pinned = match frozen.id.strip_prefix("pinned/") {
            Some(rest) => {
                let (_, name) = rest.split_once('/').context("missing model")?;
                Some(name)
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
    pub fn session_model(&self, pinned: Option<&str>) -> anyhow::Result<Model> {
        Ok(self.session_binding(pinned)?.0)
    }

    /// The trust bit is part of the opaque binding. Even a pinned model
    /// must refuse a frozen card if a settings change revokes that trust.
    pub fn session_binding(&self, pinned: Option<&str>) -> anyhow::Result<(Model, bool)> {
        let route = Route::resolve(&self.registry, pinned)?;
        Ok((route.model, route.trusted))
    }

    /// Supply this lookup to Drivers.input_tokens before reserving a call.
    pub fn input_tokens(&self, model: &Model) -> anyhow::Result<usize> {
        Ok(Route::current(&self.registry, model)?.budget.input_tokens)
    }

    fn dispatch(&self, mut request: ModelRequest) -> anyhow::Result<Dispatch> {
        let frozen = Model {
            id: std::mem::take(&mut request.model),
            reasoning_effort: request.reasoning_effort,
        };
        let Route { routed, budget, .. } = Route::current(&self.registry, &frozen)?;
        let client = self.upstream.connect(&routed)?;
        let output = routed.model.limit.output;
        let cap = budget.output_tokens as u64;
        request.model = routed.route.model;
        request.supports_reasoning = !routed.model.reasoning.is_empty();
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
