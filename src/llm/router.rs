//! LLM router. Holds an `Arc<Registry>`, resolves the per-task route via the
//! registry, and dispatches to the matching rig-backed provider wrapper.
//!
//! All provider-specific wire code lives in `providers/`. The catalog +
//! key-resolution logic lives in `registry.rs`. This file is a thin
//! coordinator.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::providers::{dispatch_chat, dispatch_stream, ProviderKind};
use crate::llm::registry::Registry;
use crate::llm::types::{AssistantMessage, ChatRequest, StreamChunk};

pub struct LlmRouter {
    registry: Arc<Registry>,
}

#[async_trait]
pub trait LlmRouterTrait: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<StreamChunk>>;
}

impl LlmRouter {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self { registry }
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }
}

#[async_trait]
impl LlmRouterTrait for LlmRouter {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage> {
        let routed = self.registry.resolve_route(request.task_type)?;
        let api_key = routed.provider.api_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "provider {} has no API key — set providers.{}.apiKey in config or export {}",
                routed.provider.id,
                routed.provider.id.as_route_name(),
                routed.provider.id.env_var_name(),
            )
        })?;
        let kind = ProviderKind::from(routed.provider.id);
        dispatch_chat(kind, &routed, api_key.expose(), request).await
    }

    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<StreamChunk>> {
        let routed = self.registry.resolve_route(request.task_type)?;
        let api_key = routed.provider.api_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "provider {} has no API key — set providers.{}.apiKey in config or export {}",
                routed.provider.id,
                routed.provider.id.as_route_name(),
                routed.provider.id.env_var_name(),
            )
        })?;
        let kind = ProviderKind::from(routed.provider.id);
        dispatch_stream(kind, &routed, api_key.expose(), request).await
    }
}
