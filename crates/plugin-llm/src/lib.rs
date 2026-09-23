//! LLM runtime layer (Phase 3a).
//!
//! Owns the model registry, route selection (retry / fallback / circuit
//! breaking), the provider adapter registry, the shared rig agent-loop driver,
//! and the rig <-> wire-type conversions. Per-provider chat/run_agent
//! implementations live in the `plugin-provider-*` crates and depend on this
//! crate for [`LlmAdapter`], [`RoutedModel`], and the loop driver.

pub mod adapter;
pub mod agent_loop;
pub mod catalog;
pub mod compact;
pub mod convert;
pub mod helpers;
pub mod registry;
pub mod router;

pub use adapter::{LlmAdapter, LlmAdapterRegistration, LlmAdapterRegistry};
pub use agent_loop::{
    run_agent_with_model, AgentRunControl, AgentRunOutput, AgentRunParams, CacheStatusSummary,
    NonReplayableAgentError, ShadowIterationSink,
};
pub use registry::{KeySource, ModelSource, ProviderEntry, Registry, ResolvedModel, RoutedModel};
pub use router::{LlmRouter, LlmRouterTrait};

use nucleus_core::ServiceKey;

/// ServiceKey for the [`Registry`] (model catalog) singleton.
pub const LLM_REGISTRY: ServiceKey<Registry> = ServiceKey::new("miumiu/llm-registry");
/// ServiceKey for the [`LlmAdapterRegistry`] singleton.
pub const LLM_ADAPTERS: ServiceKey<LlmAdapterRegistry> = ServiceKey::new("miumiu/llm-adapters");
/// ServiceKey for the [`LlmRouter`] singleton.
pub const LLM_ROUTER: ServiceKey<LlmRouter> = ServiceKey::new("miumiu/llm-router");
/// ServiceKey under which the production [`ShadowIterationSink`] is registered.
///
/// The assembly layer (`miumiu-bundle`) provides this concrete implementation
/// (it needs both the durable [`plugin_runs::RunEngine`] and [`plugin_metrics::Metrics`]
/// handles, which only exist once the bundle is assembled). Agent runtimes look
/// it up here and hand it to [`AgentRunParams`] — never via a global. The key
/// lives in this crate (not the bundle) so `plugin-agents` can consume it without
/// depending on the assembly layer.
pub const SHADOW_SINK: ServiceKey<dyn ShadowIterationSink> = ServiceKey::new("miumiu/shadow-sink");

// ---------------------------------------------------------------------------
// Nucleus plugins (migrated from root `src/composition/plugins.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::Arc;
use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin};

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Nucleus plugin loading the on-disk model catalog, building the [`Registry`],
/// and publishing it under [`LLM_REGISTRY`] alongside an empty
/// [`LlmAdapterRegistry`] under [`LLM_ADAPTERS`].
pub struct LlmRegistryPlugin;

#[async_trait::async_trait]
impl Plugin for LlmRegistryPlugin {
    fn name(&self) -> &str {
        "miumiu.llm-registry"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_config::CONFIG.name().to_string(),
                plugin_config::PATHS.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(plugin_config::CONFIG)?;
        let paths = ctx.service_key(plugin_config::PATHS)?;
        let catalog =
            catalog::load_catalog(&paths).map_err(|error| apply_error(self.name(), error))?;
        let registry = Arc::new(
            Registry::build(catalog, &config.llm)
                .map_err(|error| apply_error(self.name(), error))?,
        );
        ctx.provide_key(LLM_REGISTRY, registry).await?;
        ctx.provide_key(LLM_ADAPTERS, Arc::new(LlmAdapterRegistry::new()))
            .await
    }
}

/// Generic nucleus plugin that registers one concrete [`LlmAdapter`] into the
/// shared [`LlmAdapterRegistry`]. Each provider crate constructs one of these
/// with its adapter; the registration is dropped again on effect teardown.
pub struct LlmProviderPlugin {
    name: &'static str,
    adapter: Arc<dyn LlmAdapter>,
}

impl LlmProviderPlugin {
    pub fn new(name: &'static str, adapter: Arc<dyn LlmAdapter>) -> Self {
        Self { name, adapter }
    }
}

#[async_trait::async_trait]
impl Plugin for LlmProviderPlugin {
    fn name(&self) -> &str {
        self.name
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| vec![LLM_ADAPTERS.name().to_string()])
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let adapters = ctx.service_key(LLM_ADAPTERS)?;
        let registration = adapters
            .register(self.adapter.clone())
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.effect_fn(move || async move {
            drop(registration);
        });
        Ok(())
    }
}

/// Nucleus plugin wiring the model registry + adapter registry into the
/// [`LlmRouter`] and publishing it under [`LLM_ROUTER`].
pub struct LlmRouterPlugin;

#[async_trait::async_trait]
impl Plugin for LlmRouterPlugin {
    fn name(&self) -> &str {
        "miumiu.llm-router"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                LLM_REGISTRY.name().to_string(),
                LLM_ADAPTERS.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let registry = ctx.service_key(LLM_REGISTRY)?;
        let adapters = ctx.service_key(LLM_ADAPTERS)?;
        ctx.provide_key(
            LLM_ROUTER,
            Arc::new(LlmRouter::with_adapters(registry, adapters)),
        )
        .await
    }
}
