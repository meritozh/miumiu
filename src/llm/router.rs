//! LLM router. Holds an `Arc<Registry>`, resolves the per-task route via the
//! registry, and dispatches to the matching rig-backed provider wrapper.
//!
//! Two entry points:
//! - [`LlmRouterTrait::chat`] — single-shot completion (memory judge/extract).
//! - [`LlmRouterTrait::run_agent`] — the multi-turn agent loop (chat), driven
//!   by rig::Agent inside the per-provider wrapper.
//!
//! All provider-specific wire code lives in `providers/`. The catalog +
//! key-resolution logic lives in `registry.rs`.

use std::sync::Arc;

use async_trait::async_trait;

use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
use crate::llm::providers::{dispatch_chat, dispatch_run_agent, ProviderKind};
use crate::llm::registry::{Registry, RoutedModel};
use crate::llm::types::{AssistantMessage, ChatRequest, TaskType};

pub struct LlmRouter {
    registry: Arc<Registry>,
}

#[async_trait]
pub trait LlmRouterTrait: Send + Sync {
    /// Single-shot completion (no tools, no loop).
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
    /// One multi-turn agent turn (the chat task). Tools, streaming, and the
    /// tool-call loop are driven internally by rig::Agent.
    async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput>;
}

impl LlmRouter {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self { registry }
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }
}

/// Resolve the provider entry + API key for a task, with a clear missing-key
/// error.
fn require_keyed_route(
    registry: &Registry,
    task: TaskType,
) -> anyhow::Result<(RoutedModel<'_>, String)> {
    let routed = registry.resolve_route(task)?;
    let api_key = routed
        .provider
        .api_key
        .as_ref()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "provider {} has no API key — set providers.{}.apiKey in config or export {}",
                routed.provider.id,
                routed.provider.id.as_route_name(),
                routed.provider.id.env_var_name(),
            )
        })?
        .expose()
        .to_string();
    Ok((routed, api_key))
}

#[async_trait]
impl LlmRouterTrait for LlmRouter {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage> {
        let (routed, api_key) = require_keyed_route(&self.registry, request.task_type)?;
        let kind = ProviderKind::from(routed.provider.id);
        dispatch_chat(kind, &routed, &api_key, request).await
    }

    async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
        // The agent loop is always the Chat task.
        let (routed, api_key) = require_keyed_route(&self.registry, TaskType::Chat)?;
        let kind = ProviderKind::from(routed.provider.id);
        dispatch_run_agent(kind, &routed, &api_key, params).await
    }
}
