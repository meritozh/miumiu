//! Provider adapter registry.
//!
//! Each concrete LLM provider (codex, anthropic, openai, ...) ships its own
//! adapter struct implementing [`LlmAdapter`]. They register themselves with
//! [`LlmAdapterRegistry`]; the [`crate::router::LlmRouter`] looks them up by
//! [`ProviderId`] at request time. Registration returns an RAII handle
//! ([`LlmAdapterRegistration`]) that unregisters on drop so replacement
//! adapters (hot-swapped providers) cannot leak a stale entry.

use std::collections::HashMap;
use std::sync::{Arc, RwLock, Weak};

use anyhow::Result;
use async_trait::async_trait;

use miumiu_contracts::llm::{AssistantMessage, ChatRequest, ProviderId};

use crate::agent_loop::{AgentRunOutput, AgentRunParams};
use crate::registry::RoutedModel;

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
