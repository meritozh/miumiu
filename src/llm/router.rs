//! LLM router. Resolves the per-task route from `LlmConfig`, picks the matching
//! rig client via `providers::dispatch_*`, and surfaces results as miumiu's
//! own `AssistantMessage` / `StreamChunk` types so the rest of the codebase
//! does not have to know about rig.
//!
//! All provider-specific wire code (SSE decoding, tool-call accumulation,
//! message/content translation) lives in `providers/`. This file is a thin
//! coordinator.

use async_trait::async_trait;
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::config::{resolve_api_key, resolve_route};
use crate::llm::providers::{dispatch_chat, dispatch_stream, ProviderKind};
use crate::llm::types::{AssistantMessage, ChatRequest, LlmConfig, StreamChunk};

pub struct LlmRouter {
    config: LlmConfig,
}

#[async_trait]
pub trait LlmRouterTrait: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<StreamChunk>>;
}

impl LlmRouter {
    pub fn new(config: &LlmConfig) -> anyhow::Result<Self> {
        Ok(Self {
            config: config.clone(),
        })
    }
}

#[async_trait]
impl LlmRouterTrait for LlmRouter {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage> {
        let resolved = resolve_route(&self.config, request.task_type)?;
        let api_key = resolve_api_key(&resolved.provider_config, &resolved.route.provider);
        let kind = ProviderKind::parse(&resolved.route.provider)?;
        dispatch_chat(kind, &resolved, api_key.expose(), request).await
    }

    async fn stream(&self, request: ChatRequest) -> anyhow::Result<ReceiverStream<StreamChunk>> {
        let resolved = resolve_route(&self.config, request.task_type)?;
        let api_key = resolve_api_key(&resolved.provider_config, &resolved.route.provider);
        let kind = ProviderKind::parse(&resolved.route.provider)?;
        dispatch_stream(kind, &resolved, api_key.expose(), request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::{LlmProviderConfig, RouteConfig, TaskType};
    use std::collections::HashMap;

    fn config_with_provider(name: &str) -> LlmConfig {
        let mut providers = HashMap::new();
        providers.insert(
            name.to_string(),
            LlmProviderConfig {
                api_key: Some("stub".into()),
                base_url: None,
            },
        );
        let mut routing = HashMap::new();
        for task in [
            TaskType::Chat,
            TaskType::MemoryJudge,
            TaskType::MemoryExtract,
            TaskType::General,
        ] {
            routing.insert(
                task,
                RouteConfig {
                    provider: name.to_string(),
                    model: "stub-model".to_string(),
                },
            );
        }
        LlmConfig { providers, routing }
    }

    #[test]
    fn unknown_provider_at_route_time_is_a_clear_error() {
        let cfg = config_with_provider("not-a-real-provider");
        let router = LlmRouter::new(&cfg).unwrap();
        // We don't actually run chat() here (would require a network call);
        // we just verify that ProviderKind::parse rejects unknown names via
        // the same path the router walks.
        let resolved = resolve_route(&router.config, TaskType::Chat).unwrap();
        let err = ProviderKind::parse(&resolved.route.provider).unwrap_err();
        assert!(err.to_string().contains("Unknown LLM provider"));
    }

    #[test]
    fn router_accepts_each_known_provider_name() {
        for name in [
            "anthropic",
            "openai",
            "openrouter",
            "deepseek",
            "zai",
            "zai-anthropic",
        ] {
            let cfg = config_with_provider(name);
            let router = LlmRouter::new(&cfg).unwrap();
            let resolved = resolve_route(&router.config, TaskType::Chat).unwrap();
            assert!(ProviderKind::parse(&resolved.route.provider).is_ok());
        }
    }
}
