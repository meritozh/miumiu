//! miumiu-bundle — the assembly root for MiuMiu.
//!
//! This crate links every plugin crate, builds the [`nucleus_core::App`] by
//! mounting the selected plugin set, and returns a [`BootedApp`] that owns the
//! nucleus `App` plus its mount fibers. It is *pure assembly*: it holds no
//! `Arc<concrete business service>` fields.
//!
//! Three bundles are available:
//! - [`StandardBundle`] — full feature set (default).
//! - [`MinimalBundle`] — workspace read/write + OpenRouter only.
//! - [`ResearchBundle`] — read + web + memory + skills + OpenRouter.
//!
//! The legacy [`crate::composition::CoreComposition`] god-object facade in the
//! root crate is being retired (Phase 7c). Until then, `CoreComposition::start`
//! still works; new code should prefer [`boot`].

use std::sync::Arc;

use nucleus_core::{App, FiberHandle, MountSpec, StaticSource};

use miumiu_contracts::features::{self, FeatureProfile};
#[cfg(feature = "bundle-standard")]
use miumiu_contracts::features::{
    EXTENSION_MCP, EXTENSION_SKILLS, KNOWLEDGE_MEMORY, NETWORK_WEB, ORCHESTRATION_DELEGATE,
    ORCHESTRATION_WORKFLOW, PROCESS_SHELL,
};
#[cfg(feature = "bundle-research")]
use miumiu_contracts::features::{EXTENSION_SKILLS, KNOWLEDGE_MEMORY, NETWORK_WEB, WORKSPACE_READ};
#[cfg(any(feature = "bundle-standard", feature = "bundle-minimal"))]
use miumiu_contracts::features::{WORKSPACE_READ, WORKSPACE_WRITE};
use miumiu_contracts::llm::{ProviderId, RouteConfig};
use miumiu_contracts::paths::RuntimePaths;
use plugin_agents::{AgentRuntimePlugin, SubagentRuntimePlugin};
use plugin_config::{AppConfig, ConfigPlugin, CONFIG};
use plugin_context::ContextPlugin;
use plugin_extensions::ExtensionCatalogPlugin;
use plugin_llm::{LlmProviderPlugin, LlmRegistryPlugin, LlmRouterPlugin};
use plugin_metrics::MetricsPlugin;
use plugin_prompts::PromptRuntimePlugin;
use plugin_runs::RunPlugin;
use plugin_sandbox::SandboxPlugin;
use plugin_sessions::SessionRuntimePlugin;
use plugin_store::StorePlugin;
use plugin_tasks::TaskRuntimePlugin;
use plugin_tools::ToolRuntimePlugin;

// ---------------------------------------------------------------------------
// Feature-gated plugin imports
// ---------------------------------------------------------------------------

#[cfg(feature = "feature-skills")]
use plugin_extensions::SkillsFeaturePlugin;
#[cfg(feature = "feature-delegate")]
use plugin_feature_delegate::DelegateFeaturePlugin;
#[cfg(feature = "feature-mcp")]
use plugin_feature_mcp::McpFeaturePlugin;
#[cfg(feature = "feature-memory")]
use plugin_feature_memory::MemoryPlugin;
#[cfg(feature = "feature-shell")]
use plugin_feature_shell::ShellFeaturePlugin;
#[cfg(feature = "feature-web")]
use plugin_feature_web::WebFeaturePlugin;
#[cfg(feature = "feature-workflow")]
use plugin_feature_workflow::WorkflowFeaturePlugin;
#[cfg(feature = "feature-workspace-read")]
use plugin_feature_workspace_read::WorkspaceReadFeaturePlugin;
#[cfg(feature = "feature-workspace-write")]
use plugin_feature_workspace_write::WorkspaceWriteFeaturePlugin;
#[cfg(any(
    feature = "feature-delegate",
    feature = "feature-mcp",
    feature = "feature-workflow"
))]
use plugin_graph::GraphPlugin;

// ---------------------------------------------------------------------------
// Bundle trait
// ---------------------------------------------------------------------------

// The working-context wiring and the shadow-iteration sink are now single-sourced
// in the plugin layer (plugin-context / plugin-runs) so both this bundle and the
// legacy root composition mount the *same* plugins.
pub use plugin_context::{WorkingContextAttachPlugin, WorkingContextStorePlugin};
pub use plugin_runs::{BundleShadowSink, BundleShadowSinkPlugin};

#[cfg(not(any(
    feature = "bundle-standard",
    feature = "bundle-minimal",
    feature = "bundle-research"
)))]
compile_error!("select exactly one MiuMiu bundle feature");

/// Describes a pre-assembled set of plugins that can be mounted into a nucleus
/// [`App`]. Implemented by [`StandardBundle`], [`MinimalBundle`], and
/// [`ResearchBundle`].
pub trait Bundle {
    /// Human-readable bundle name (e.g. `"standard"`).
    fn name() -> &'static str;
    /// Default agent feature profile for this bundle.
    fn default_profile() -> FeatureProfile;
    /// Build the [`StaticSource`] that registers every plugin factory.
    fn source(paths: RuntimePaths) -> StaticSource;
    /// Ordered list of [`MountSpec`]s to mount at startup.
    fn host_plugins() -> Vec<MountSpec>;
    /// Feature IDs compiled into this bundle.
    fn compiled_features() -> &'static [&'static str];
    /// Provider IDs compiled into this bundle.
    fn compiled_providers() -> &'static [ProviderId];
}

// ---------------------------------------------------------------------------
// BootedApp — pure assembly handle
// ---------------------------------------------------------------------------

/// The result of [`boot`]: a mounted nucleus [`App`] plus the fibers created
/// during startup. This struct holds **no** business-service `Arc` fields —
/// consumers pull services on-demand via `app.context().service_key(...)`.
pub struct BootedApp {
    pub app: App,
    pub fibers: Vec<FiberHandle>,
}

impl BootedApp {
    /// Shut down the app (unmount plugins, stop fibers).
    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.app.shutdown().await.map_err(anyhow::Error::from)
    }
}

// ---------------------------------------------------------------------------
// Plugin source construction
// ---------------------------------------------------------------------------

fn core_source(paths: RuntimePaths, default_profile: FeatureProfile) -> StaticSource {
    let mut source = StaticSource::new()
        .register("miumiu.config", {
            let paths = paths.clone();
            move |_| {
                Ok(Arc::new(ConfigPlugin::new(
                    paths.clone(),
                    default_profile.clone(),
                )))
            }
        })
        .register("miumiu.runtime-store", |_| Ok(Arc::new(StorePlugin)))
        .register("miumiu.context", |_| Ok(Arc::new(ContextPlugin)))
        .register("miumiu.llm-registry", |_| Ok(Arc::new(LlmRegistryPlugin)))
        .register("miumiu.llm-router", |_| Ok(Arc::new(LlmRouterPlugin)))
        .register("miumiu.sandbox", |_| Ok(Arc::new(SandboxPlugin)))
        .register("miumiu.tool-runtime", |_| Ok(Arc::new(ToolRuntimePlugin)))
        .register("miumiu.metrics", |_| Ok(Arc::new(MetricsPlugin)))
        .register("miumiu.runs", |_| Ok(Arc::new(RunPlugin)))
        .register("miumiu.shadow-sink", |_| {
            Ok(Arc::new(BundleShadowSinkPlugin))
        })
        .register("miumiu.working-context", |_| {
            Ok(Arc::new(WorkingContextStorePlugin))
        })
        .register("miumiu.working-context-attach", |_| {
            Ok(Arc::new(WorkingContextAttachPlugin))
        })
        .register("miumiu.subagents", |_| Ok(Arc::new(SubagentRuntimePlugin)))
        .register("miumiu.tasks", |_| Ok(Arc::new(TaskRuntimePlugin)))
        .register("miumiu.prompts", |_| Ok(Arc::new(PromptRuntimePlugin)))
        .register("miumiu.agents", |_| Ok(Arc::new(AgentRuntimePlugin)))
        .register("miumiu.sessions", |_| Ok(Arc::new(SessionRuntimePlugin)))
        .register("miumiu.extensions", |_| {
            Ok(Arc::new(ExtensionCatalogPlugin))
        });

    #[cfg(feature = "provider-codex")]
    {
        source = source.register("miumiu.provider.codex", |_| {
            Ok(Arc::new(LlmProviderPlugin::new(
                "miumiu.provider.codex",
                Arc::new(plugin_provider_codex::CodexAdapter),
            )))
        });
    }
    #[cfg(feature = "provider-anthropic")]
    {
        source = source.register("miumiu.provider.anthropic", |_| {
            Ok(Arc::new(LlmProviderPlugin::new(
                "miumiu.provider.anthropic",
                Arc::new(plugin_provider_anthropic::AnthropicAdapter),
            )))
        });
    }
    #[cfg(feature = "provider-openai")]
    {
        source = source.register("miumiu.provider.openai", |_| {
            Ok(Arc::new(LlmProviderPlugin::new(
                "miumiu.provider.openai",
                Arc::new(plugin_provider_openai::OpenAiAdapter),
            )))
        });
    }
    #[cfg(feature = "provider-openrouter")]
    {
        source = source.register("miumiu.provider.openrouter", |_| {
            Ok(Arc::new(LlmProviderPlugin::new(
                "miumiu.provider.openrouter",
                Arc::new(plugin_provider_openrouter::OpenRouterAdapter),
            )))
        });
    }
    #[cfg(feature = "provider-deepseek")]
    {
        source = source.register("miumiu.provider.deepseek", |_| {
            Ok(Arc::new(LlmProviderPlugin::new(
                "miumiu.provider.deepseek",
                Arc::new(plugin_provider_deepseek::DeepSeekAdapter),
            )))
        });
    }
    #[cfg(feature = "provider-zai")]
    {
        source = source.register("miumiu.provider.zai", |_| {
            Ok(Arc::new(LlmProviderPlugin::new(
                "miumiu.provider.zai",
                Arc::new(plugin_provider_zai::ZAiAdapter),
            )))
        });
    }
    #[cfg(feature = "provider-custom")]
    {
        source = source.register("miumiu.provider.custom", |_| {
            Ok(Arc::new(LlmProviderPlugin::new(
                "miumiu.provider.custom",
                Arc::new(plugin_provider_custom::CustomAdapter),
            )))
        });
    }
    #[cfg(feature = "feature-memory")]
    {
        source = source.register("miumiu.memory", |_| Ok(Arc::new(MemoryPlugin)));
    }
    #[cfg(any(
        feature = "feature-delegate",
        feature = "feature-mcp",
        feature = "feature-workflow"
    ))]
    {
        source = source.register("miumiu.graph", |_| Ok(Arc::new(GraphPlugin)));
    }
    #[cfg(feature = "feature-skills")]
    {
        source = source.register("miumiu.feature.skills", |_| {
            Ok(Arc::new(SkillsFeaturePlugin))
        });
    }
    #[cfg(feature = "feature-delegate")]
    {
        source = source.register("miumiu.feature.delegate", |_| {
            Ok(Arc::new(DelegateFeaturePlugin))
        });
    }
    #[cfg(feature = "feature-mcp")]
    {
        source = source.register("miumiu.feature.mcp", |_| Ok(Arc::new(McpFeaturePlugin)));
    }
    #[cfg(feature = "feature-workflow")]
    {
        source = source.register("miumiu.feature.workflow", |_| {
            Ok(Arc::new(WorkflowFeaturePlugin))
        });
    }
    #[cfg(feature = "feature-workspace-read")]
    {
        source = source.register("miumiu.feature.workspace-read", |_| {
            Ok(Arc::new(WorkspaceReadFeaturePlugin))
        });
    }
    #[cfg(feature = "feature-workspace-write")]
    {
        source = source.register("miumiu.feature.workspace-write", |_| {
            Ok(Arc::new(WorkspaceWriteFeaturePlugin))
        });
    }
    #[cfg(feature = "feature-shell")]
    {
        source = source.register("miumiu.feature.shell", |_| Ok(Arc::new(ShellFeaturePlugin)));
    }
    #[cfg(feature = "feature-web")]
    {
        source = source.register("miumiu.feature.web", |_| Ok(Arc::new(WebFeaturePlugin)));
    }
    source
}

fn core_mounts() -> Vec<MountSpec> {
    let mut plugins = [
        "miumiu.config",
        "miumiu.runtime-store",
        "miumiu.working-context",
        "miumiu.context",
        "miumiu.working-context-attach",
        "miumiu.llm-registry",
    ]
    .into_iter()
    .map(MountSpec::new)
    .collect::<Vec<_>>();
    #[cfg(feature = "provider-codex")]
    plugins.push(MountSpec::new("miumiu.provider.codex"));
    #[cfg(feature = "provider-anthropic")]
    plugins.push(MountSpec::new("miumiu.provider.anthropic"));
    #[cfg(feature = "provider-openai")]
    plugins.push(MountSpec::new("miumiu.provider.openai"));
    #[cfg(feature = "provider-openrouter")]
    plugins.push(MountSpec::new("miumiu.provider.openrouter"));
    #[cfg(feature = "provider-deepseek")]
    plugins.push(MountSpec::new("miumiu.provider.deepseek"));
    #[cfg(feature = "provider-zai")]
    plugins.push(MountSpec::new("miumiu.provider.zai"));
    #[cfg(feature = "provider-custom")]
    plugins.push(MountSpec::new("miumiu.provider.custom"));
    plugins.extend(
        [
            "miumiu.llm-router",
            "miumiu.sandbox",
            "miumiu.tool-runtime",
            "miumiu.metrics",
            "miumiu.runs",
            "miumiu.shadow-sink",
            "miumiu.subagents",
            "miumiu.tasks",
            "miumiu.prompts",
            "miumiu.agents",
            "miumiu.extensions",
        ]
        .into_iter()
        .map(MountSpec::new),
    );
    plugins
}

// ---------------------------------------------------------------------------
// Standard bundle
// ---------------------------------------------------------------------------

#[cfg(feature = "bundle-standard")]
pub struct StandardBundle;

#[cfg(feature = "bundle-standard")]
impl Bundle for StandardBundle {
    fn name() -> &'static str {
        "standard"
    }

    fn default_profile() -> FeatureProfile {
        features::standard_profile()
    }

    fn source(paths: RuntimePaths) -> StaticSource {
        core_source(paths, Self::default_profile())
    }

    fn host_plugins() -> Vec<MountSpec> {
        let mut plugins = core_mounts();
        plugins.extend([
            MountSpec::new("miumiu.feature.workspace-read"),
            MountSpec::new("miumiu.feature.workspace-write"),
            MountSpec::new("miumiu.feature.shell"),
            MountSpec::new("miumiu.feature.web"),
            MountSpec::new("miumiu.memory"),
            MountSpec::new("miumiu.graph"),
            MountSpec::new("miumiu.feature.skills"),
            MountSpec::new("miumiu.feature.delegate"),
            MountSpec::new("miumiu.feature.mcp"),
            MountSpec::new("miumiu.feature.workflow"),
            MountSpec::new("miumiu.sessions"),
        ]);
        plugins
    }

    fn compiled_features() -> &'static [&'static str] {
        &[
            WORKSPACE_READ,
            WORKSPACE_WRITE,
            PROCESS_SHELL,
            NETWORK_WEB,
            KNOWLEDGE_MEMORY,
            EXTENSION_SKILLS,
            EXTENSION_MCP,
            ORCHESTRATION_DELEGATE,
            ORCHESTRATION_WORKFLOW,
        ]
    }

    fn compiled_providers() -> &'static [ProviderId] {
        &[
            ProviderId::Codex,
            ProviderId::Anthropic,
            ProviderId::OpenAi,
            ProviderId::OpenRouter,
            ProviderId::DeepSeek,
            ProviderId::ZAi,
            ProviderId::ZAiAnthropic,
        ]
    }
}

// ---------------------------------------------------------------------------
// Minimal bundle
// ---------------------------------------------------------------------------

#[cfg(feature = "bundle-minimal")]
pub struct MinimalBundle;

#[cfg(feature = "bundle-minimal")]
impl Bundle for MinimalBundle {
    fn name() -> &'static str {
        "minimal"
    }

    fn default_profile() -> FeatureProfile {
        features::minimal_profile()
    }

    fn source(paths: RuntimePaths) -> StaticSource {
        core_source(paths, Self::default_profile())
    }

    fn host_plugins() -> Vec<MountSpec> {
        let mut plugins = core_mounts();
        plugins.extend([
            MountSpec::new("miumiu.feature.workspace-read"),
            MountSpec::new("miumiu.feature.workspace-write"),
            MountSpec::new("miumiu.sessions"),
        ]);
        plugins
    }

    fn compiled_features() -> &'static [&'static str] {
        &[WORKSPACE_READ, WORKSPACE_WRITE]
    }

    fn compiled_providers() -> &'static [ProviderId] {
        &[ProviderId::OpenRouter]
    }
}

// ---------------------------------------------------------------------------
// Research bundle
// ---------------------------------------------------------------------------

#[cfg(feature = "bundle-research")]
pub struct ResearchBundle;

#[cfg(feature = "bundle-research")]
impl Bundle for ResearchBundle {
    fn name() -> &'static str {
        "research"
    }

    fn default_profile() -> FeatureProfile {
        features::research_profile()
    }

    fn source(paths: RuntimePaths) -> StaticSource {
        core_source(paths, Self::default_profile())
    }

    fn host_plugins() -> Vec<MountSpec> {
        let mut plugins = core_mounts();
        plugins.extend([
            MountSpec::new("miumiu.feature.workspace-read"),
            MountSpec::new("miumiu.feature.web"),
            MountSpec::new("miumiu.memory"),
            MountSpec::new("miumiu.feature.skills"),
            MountSpec::new("miumiu.sessions"),
        ]);
        plugins
    }

    fn compiled_features() -> &'static [&'static str] {
        &[
            WORKSPACE_READ,
            NETWORK_WEB,
            KNOWLEDGE_MEMORY,
            EXTENSION_SKILLS,
        ]
    }

    fn compiled_providers() -> &'static [ProviderId] {
        &[ProviderId::OpenRouter]
    }
}

// ---------------------------------------------------------------------------
// Default bundle alias
// ---------------------------------------------------------------------------

#[cfg(all(not(feature = "bundle-standard"), feature = "bundle-minimal"))]
pub type DefaultBundle = MinimalBundle;
#[cfg(all(
    not(feature = "bundle-standard"),
    not(feature = "bundle-minimal"),
    feature = "bundle-research"
))]
pub type DefaultBundle = ResearchBundle;
#[cfg(feature = "bundle-standard")]
pub type DefaultBundle = StandardBundle;

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Validate that the loaded config only references features and providers that
/// are compiled into the bundle.
pub fn validate_bundle_config<B: Bundle>(config: &AppConfig) -> anyhow::Result<()> {
    let compiled_features = B::compiled_features();
    for profile in config.agents.profiles.values() {
        let snapshot = profile.snapshot()?;
        for (instance, grant) in &snapshot.grants {
            anyhow::ensure!(
                compiled_features.contains(&grant.feature.as_str()),
                "feature `{}` is selected by profile `{}` but not compiled into bundle `{}`",
                grant.feature,
                snapshot.profile_id,
                B::name()
            );
            // These bundles mount one canonical instance per feature. The core
            // contract can represent other IDs, but no host tools resolve them.
            anyhow::ensure!(
                instance.as_str() == grant.feature.as_str(),
                "feature instance `{instance}` in profile `{}` is not mounted by bundle `{}`; use instance id `{}` for this feature",
                snapshot.profile_id,
                B::name(),
                grant.feature
            );
        }
    }
    for route in config.llm.routing.values() {
        validate_route_compiled::<B>(route)?;
    }
    Ok(())
}

fn validate_route_compiled<B: Bundle>(route: &RouteConfig) -> anyhow::Result<()> {
    let provider = ProviderId::from_route_name(&route.provider)
        .ok_or_else(|| anyhow::anyhow!("unknown LLM provider `{}`", route.provider))?;
    anyhow::ensure!(
        B::compiled_providers().contains(&provider),
        "LLM provider `{provider}` is configured but not compiled into bundle `{}`",
        B::name()
    );
    if let Some(fallback) = &route.fallback {
        validate_route_compiled::<B>(fallback)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Boot — the new assembly entry point
// ---------------------------------------------------------------------------

async fn shutdown_after_start_failure(app: &App, error: anyhow::Error) -> anyhow::Error {
    match app.shutdown().await {
        Ok(()) => error,
        Err(shutdown) => anyhow::anyhow!("{error}; startup rollback failed: {shutdown}"),
    }
}

/// Build and mount the nucleus [`App`] for the given bundle.
///
/// This replaces the old `CoreComposition::start` mounting sequence. It returns
/// a [`BootedApp`] that owns the `App` and its mount fibers. Consumers pull
/// business services on-demand via `booted.app.context().service_key(...)`.
pub async fn boot<B: Bundle>(paths: &RuntimePaths) -> anyhow::Result<BootedApp> {
    let app = App::new().with_static(B::source(paths.clone()));
    let mut specs = B::host_plugins().into_iter();
    let config_spec = specs
        .next()
        .ok_or_else(|| anyhow::anyhow!("{} bundle has no config plugin", B::name()))?;
    anyhow::ensure!(
        config_spec.name == "miumiu.config",
        "{} bundle must mount miumiu.config first",
        B::name()
    );
    let mut fibers = app
        .mount_batch([config_spec])
        .await
        .map_err(|error| anyhow::anyhow!("{} bundle config failed: {error}", B::name()))?;
    let context = app.context();
    let config = context.service_key(CONFIG)?;
    if let Err(error) = validate_bundle_config::<B>(&config) {
        return Err(shutdown_after_start_failure(&app, error).await);
    }
    match app.mount_batch(specs).await {
        Ok(mut mounted) => fibers.append(&mut mounted),
        Err(error) => {
            let error = anyhow::anyhow!("{} bundle failed: {error}", B::name());
            return Err(shutdown_after_start_failure(&app, error).await);
        }
    }
    Ok(BootedApp { app, fibers })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bundle_profile_contains_only_compiled_features() {
        let snapshot = DefaultBundle::default_profile().snapshot().unwrap();
        for grant in snapshot.grants.values() {
            assert!(
                DefaultBundle::compiled_features().contains(&grant.feature.as_str()),
                "{} is not compiled into {}",
                grant.feature,
                DefaultBundle::name()
            );
        }
    }
}
