use anyhow::Result;
use miumiu_contracts::llm::ProviderId;
use std::{
    collections::HashMap,
    sync::{Arc, RwLock, Weak},
};
pub trait AdapterIdentity {
    fn provider_id(&self) -> ProviderId;
}

struct AdapterEntry<A: ?Sized> {
    generation: u64,
    adapter: Arc<A>,
}

struct AdapterRegistryState<A: ?Sized> {
    generation: u64,
    adapters: HashMap<ProviderId, AdapterEntry<A>>,
}

pub struct LlmAdapterRegistry<A: ?Sized> {
    state: Arc<RwLock<AdapterRegistryState<A>>>,
}

pub struct LlmAdapterRegistration<A: ?Sized> {
    state: Weak<RwLock<AdapterRegistryState<A>>>,
    provider: ProviderId,
    generation: u64,
}

impl<A: AdapterIdentity + ?Sized> LlmAdapterRegistry<A> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, adapter: Arc<A>) -> Result<LlmAdapterRegistration<A>> {
        let provider = adapter.provider_id();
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

    pub fn replace(&self, adapter: Arc<A>) -> LlmAdapterRegistration<A> {
        let provider = adapter.provider_id();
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

    pub fn get(&self, provider: ProviderId) -> Option<Arc<A>> {
        self.get_versioned(provider).map(|(_, adapter)| adapter)
    }

    pub fn get_versioned(&self, provider: ProviderId) -> Option<(u64, Arc<A>)> {
        self.state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .adapters
            .get(&provider)
            .map(|entry| (entry.generation, entry.adapter.clone()))
    }

    pub fn contains(&self, provider: ProviderId) -> bool {
        self.get(provider).is_some()
    }
}

impl<A: ?Sized> Drop for LlmAdapterRegistration<A> {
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

impl<A: ?Sized> Default for LlmAdapterRegistry<A> {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(AdapterRegistryState {
                generation: 0,
                adapters: HashMap::new(),
            })),
        }
    }
}
impl<A: ?Sized> Clone for LlmAdapterRegistry<A> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}
