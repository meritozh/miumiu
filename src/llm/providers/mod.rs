//! Provider dispatch.
//!
//! Two paths per provider:
//! - `chat` — single-shot completion (MemoryDream/MemoryLawyer) via
//!   `helpers::run_chat` + `convert::chat_request_to_rig`.
//! - `run_agent` — the multi-turn agent loop via `agent_loop::run_agent_with_model`,
//!   which drives `rig::Agent` over `MiumiuTool` tools.
//!
//! Routing decisions (which provider, which model, which key) come from the
//! `Registry`; each `dispatch_*` call receives a `RoutedModel<'_>` that
//! carries the resolved provider entry, model info, and route.

pub mod agent_loop;
#[cfg(feature = "provider-anthropic")]
pub mod anthropic;
#[cfg(feature = "provider-codex")]
pub mod codex;
pub mod convert;
#[cfg(feature = "provider-deepseek")]
pub mod deepseek;
pub mod helpers;
#[cfg(feature = "provider-openai")]
pub mod openai;
#[cfg(feature = "provider-openrouter")]
pub mod openrouter;
#[cfg(feature = "provider-zai")]
pub mod zai;
#[cfg(feature = "provider-zai-anthropic")]
pub mod zai_anthropic;

use std::collections::HashMap;
use std::sync::{Arc, RwLock, Weak};

use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
use crate::llm::registry::RoutedModel;
use crate::llm::types::{AssistantMessage, ChatRequest, ProviderId};
use anyhow::Result;
use async_trait::async_trait;

#[async_trait]
pub trait LlmAdapter: Send + Sync {
    fn provider(&self) -> ProviderId;

    async fn chat(
        &self,
        routed: &RoutedModel<'_>,
        api_key: &str,
        request: ChatRequest,
    ) -> Result<AssistantMessage>;

    async fn run_agent(
        &self,
        routed: &RoutedModel<'_>,
        api_key: &str,
        params: AgentRunParams,
    ) -> Result<AgentRunOutput>;
}

#[derive(Clone)]
struct AdapterEntry {
    generation: u64,
    adapter: Arc<dyn LlmAdapter>,
}

#[derive(Default)]
struct AdapterRegistryState {
    generation: u64,
    adapters: HashMap<ProviderId, AdapterEntry>,
}

#[derive(Clone, Default)]
pub struct LlmAdapterRegistry {
    state: Arc<RwLock<AdapterRegistryState>>,
}

pub struct LlmAdapterRegistration {
    state: Weak<RwLock<AdapterRegistryState>>,
    provider: ProviderId,
    generation: u64,
}

impl LlmAdapterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, adapter: Arc<dyn LlmAdapter>) -> Result<LlmAdapterRegistration> {
        let provider = adapter.provider();
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|error| error.into_inner());
        anyhow::ensure!(
            !state.adapters.contains_key(&provider),
            "LLM adapter `{provider}` is already registered"
        );
        state.generation = state.generation.saturating_add(1);
        let generation = state.generation;
        state.adapters.insert(
            provider,
            AdapterEntry {
                generation,
                adapter,
            },
        );
        Ok(LlmAdapterRegistration {
            state: Arc::downgrade(&self.state),
            provider,
            generation,
        })
    }

    pub fn replace(&self, adapter: Arc<dyn LlmAdapter>) -> LlmAdapterRegistration {
        let provider = adapter.provider();
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|error| error.into_inner());
        state.generation = state.generation.saturating_add(1);
        let generation = state.generation;
        state.adapters.insert(
            provider,
            AdapterEntry {
                generation,
                adapter,
            },
        );
        LlmAdapterRegistration {
            state: Arc::downgrade(&self.state),
            provider,
            generation,
        }
    }

    pub fn get(&self, provider: ProviderId) -> Option<Arc<dyn LlmAdapter>> {
        self.state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .adapters
            .get(&provider)
            .map(|entry| entry.adapter.clone())
    }

    pub fn contains(&self, provider: ProviderId) -> bool {
        self.get(provider).is_some()
    }
}

impl Drop for LlmAdapterRegistration {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = state.write().unwrap_or_else(|error| error.into_inner());
        if state
            .adapters
            .get(&self.provider)
            .is_some_and(|entry| entry.generation == self.generation)
        {
            state.adapters.remove(&self.provider);
            state.generation = state.generation.saturating_add(1);
        }
    }
}

macro_rules! adapter {
    ($name:ident, $provider:expr, $module:ident) => {
        pub struct $name;

        #[async_trait]
        impl LlmAdapter for $name {
            fn provider(&self) -> ProviderId {
                $provider
            }

            async fn chat(
                &self,
                routed: &RoutedModel<'_>,
                api_key: &str,
                request: ChatRequest,
            ) -> Result<AssistantMessage> {
                $module::chat(routed, api_key, request).await
            }

            async fn run_agent(
                &self,
                routed: &RoutedModel<'_>,
                api_key: &str,
                params: AgentRunParams,
            ) -> Result<AgentRunOutput> {
                $module::run_agent(routed, api_key, params).await
            }
        }
    };
}

#[cfg(feature = "provider-codex")]
adapter!(CodexAdapter, ProviderId::Codex, codex);
#[cfg(feature = "provider-anthropic")]
adapter!(AnthropicAdapter, ProviderId::Anthropic, anthropic);
#[cfg(feature = "provider-openai")]
adapter!(OpenAiAdapter, ProviderId::OpenAi, openai);
#[cfg(feature = "provider-openrouter")]
adapter!(OpenRouterAdapter, ProviderId::OpenRouter, openrouter);
#[cfg(feature = "provider-deepseek")]
adapter!(DeepSeekAdapter, ProviderId::DeepSeek, deepseek);
#[cfg(feature = "provider-zai")]
adapter!(ZAiAdapter, ProviderId::ZAi, zai);
#[cfg(feature = "provider-zai-anthropic")]
adapter!(ZAiAnthropicAdapter, ProviderId::ZAiAnthropic, zai_anthropic);

pub fn builtin_adapters() -> Vec<Arc<dyn LlmAdapter>> {
    vec![
        #[cfg(feature = "provider-codex")]
        Arc::new(CodexAdapter),
        #[cfg(feature = "provider-anthropic")]
        Arc::new(AnthropicAdapter),
        #[cfg(feature = "provider-openai")]
        Arc::new(OpenAiAdapter),
        #[cfg(feature = "provider-openrouter")]
        Arc::new(OpenRouterAdapter),
        #[cfg(feature = "provider-deepseek")]
        Arc::new(DeepSeekAdapter),
        #[cfg(feature = "provider-zai")]
        Arc::new(ZAiAdapter),
        #[cfg(feature = "provider-zai-anthropic")]
        Arc::new(ZAiAnthropicAdapter),
    ]
}

#[cfg(all(test, feature = "provider-openrouter"))]
mod tests {
    use super::*;

    #[test]
    fn stale_registration_cannot_remove_replacement() {
        let registry = LlmAdapterRegistry::new();
        let old = registry.register(Arc::new(OpenRouterAdapter)).unwrap();
        let replacement = registry.replace(Arc::new(OpenRouterAdapter));

        drop(old);
        assert!(registry.contains(ProviderId::OpenRouter));

        drop(replacement);
        assert!(!registry.contains(ProviderId::OpenRouter));
    }
}
