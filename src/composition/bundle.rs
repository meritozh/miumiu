use std::sync::Arc;

use nucleus_core::{App, FiberHandle, MountSpec, StaticSource};

use crate::agent::factory::AgentFactory;
use crate::agent::prompt::PromptRuntime;
use crate::agent::subagent::SubAgentRegistry;
use crate::llm::providers::LlmAdapterRegistry;
use crate::llm::registry::Registry as LlmRegistry;
use crate::llm::router::LlmRouter;
use crate::llm::types::{ProviderId, RouteConfig};
use crate::memory::paths::RuntimePaths;
use crate::runtime::chat_runtime::SessionRuntime;
use crate::runtime::config::AppConfig;
use crate::runtime::metrics::Metrics;
use crate::runtime::run::RunEngine;
use crate::runtime::store::RuntimeStore;
use crate::runtime::task_broker::TaskBroker;
use crate::skills::SkillPackage;
use crate::tools::registry::ToolRegistry;
use crate::tools::sandbox::Sandbox;
use crate::workflow::WorkflowRunner;

#[cfg(feature = "feature-delegate")]
use super::plugins::DelegateFeaturePlugin;
#[cfg(any(
    feature = "feature-delegate",
    feature = "feature-mcp",
    feature = "feature-workflow"
))]
use super::plugins::GraphPlugin;
#[cfg(feature = "feature-mcp")]
use super::plugins::McpFeaturePlugin;
#[cfg(feature = "feature-memory")]
use super::plugins::MemoryPlugin;
#[cfg(feature = "feature-shell")]
use super::plugins::ShellFeaturePlugin;
#[cfg(feature = "feature-skills")]
use super::plugins::SkillsFeaturePlugin;
#[cfg(feature = "feature-web")]
use super::plugins::WebFeaturePlugin;
#[cfg(feature = "feature-workflow")]
use super::plugins::WorkflowFeaturePlugin;
#[cfg(feature = "feature-workspace-read")]
use super::plugins::WorkspaceReadFeaturePlugin;
#[cfg(feature = "feature-workspace-write")]
use super::plugins::WorkspaceWriteFeaturePlugin;
use super::plugins::{
    AgentRuntimePlugin, ConfigPlugin, ContextPlugin, ExtensionCatalogPlugin, LlmProviderPlugin,
    LlmRegistryPlugin, LlmRouterPlugin, MetricsPlugin, PromptRuntimePlugin, RunPlugin,
    SandboxPlugin, SessionRuntimePlugin, StorePlugin, SubagentRuntimePlugin, TaskRuntimePlugin,
    ToolRuntimePlugin,
};
use super::services;
use plugin_context::{WorkingContextAttachPlugin, WorkingContextStorePlugin};
use plugin_runs::BundleShadowSinkPlugin;

// Per-provider assembly constructors (free functions, see plugins.rs).
#[cfg(feature = "provider-anthropic")]
use super::plugins::anthropic_provider_plugin;
#[cfg(feature = "provider-codex")]
use super::plugins::codex_provider_plugin;
#[cfg(feature = "provider-custom")]
use super::plugins::custom_provider_plugin;
#[cfg(feature = "provider-deepseek")]
use super::plugins::deepseek_provider_plugin;
#[cfg(feature = "provider-openai")]
use super::plugins::openai_provider_plugin;
#[cfg(feature = "provider-openrouter")]
use super::plugins::openrouter_provider_plugin;
#[cfg(feature = "provider-zai")]
use super::plugins::zai_provider_plugin;

#[cfg(not(any(
    feature = "bundle-standard",
    feature = "bundle-minimal",
    feature = "bundle-research"
)))]
compile_error!("select exactly one MiuMiu bundle feature");

/// Legacy bundle descriptor.
///
/// The canonical definition lives in `crates/miumiu-bundle` (`miumiu_bundle::Bundle`).
/// This root-side copy is retained until Phase 7c inverts the dependency
/// (root → miumiu-bundle) and removes `CoreComposition`. New code should
/// prefer `miumiu_bundle::boot`.
pub trait Bundle {
    fn name() -> &'static str;
    fn default_profile() -> crate::features::FeatureProfile;
    fn source(paths: RuntimePaths) -> StaticSource;
    fn host_plugins() -> Vec<MountSpec>;
    fn compiled_features() -> &'static [&'static str];
    fn compiled_providers() -> &'static [ProviderId];
}

pub struct StandardBundle;
pub struct MinimalBundle;
pub struct ResearchBundle;

fn core_source(
    paths: RuntimePaths,
    default_profile: crate::features::FeatureProfile,
) -> StaticSource {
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
            Ok(Arc::new(codex_provider_plugin()))
        });
    }
    #[cfg(feature = "provider-anthropic")]
    {
        source = source.register("miumiu.provider.anthropic", |_| {
            Ok(Arc::new(anthropic_provider_plugin()))
        });
    }
    #[cfg(feature = "provider-openai")]
    {
        source = source.register("miumiu.provider.openai", |_| {
            Ok(Arc::new(openai_provider_plugin()))
        });
    }
    #[cfg(feature = "provider-openrouter")]
    {
        source = source.register("miumiu.provider.openrouter", |_| {
            Ok(Arc::new(openrouter_provider_plugin()))
        });
    }
    #[cfg(feature = "provider-deepseek")]
    {
        source = source.register("miumiu.provider.deepseek", |_| {
            Ok(Arc::new(deepseek_provider_plugin()))
        });
    }
    #[cfg(feature = "provider-zai")]
    {
        source = source.register("miumiu.provider.zai", |_| {
            Ok(Arc::new(zai_provider_plugin()))
        });
    }
    #[cfg(feature = "provider-custom")]
    {
        source = source.register("miumiu.provider.custom", |_| {
            Ok(Arc::new(custom_provider_plugin()))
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

#[cfg(feature = "bundle-standard")]
impl Bundle for StandardBundle {
    fn name() -> &'static str {
        "standard"
    }

    fn default_profile() -> crate::features::FeatureProfile {
        crate::features::standard_profile()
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
            crate::features::WORKSPACE_READ,
            crate::features::WORKSPACE_WRITE,
            crate::features::PROCESS_SHELL,
            crate::features::NETWORK_WEB,
            crate::features::KNOWLEDGE_MEMORY,
            crate::features::EXTENSION_SKILLS,
            crate::features::EXTENSION_MCP,
            crate::features::ORCHESTRATION_DELEGATE,
            crate::features::ORCHESTRATION_WORKFLOW,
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
            #[cfg(feature = "provider-custom")]
            ProviderId::Custom,
        ]
    }
}

#[cfg(feature = "bundle-minimal")]
impl Bundle for MinimalBundle {
    fn name() -> &'static str {
        "minimal"
    }

    fn default_profile() -> crate::features::FeatureProfile {
        crate::features::minimal_profile()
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
        &[
            crate::features::WORKSPACE_READ,
            crate::features::WORKSPACE_WRITE,
        ]
    }

    fn compiled_providers() -> &'static [ProviderId] {
        &[ProviderId::OpenRouter]
    }
}

#[cfg(feature = "bundle-research")]
impl Bundle for ResearchBundle {
    fn name() -> &'static str {
        "research"
    }

    fn default_profile() -> crate::features::FeatureProfile {
        crate::features::research_profile()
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
            crate::features::WORKSPACE_READ,
            crate::features::NETWORK_WEB,
            crate::features::KNOWLEDGE_MEMORY,
            crate::features::EXTENSION_SKILLS,
        ]
    }

    fn compiled_providers() -> &'static [ProviderId] {
        &[ProviderId::OpenRouter]
    }
}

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

/// Assembly-period facade that extracts ~25 business-service `Arc` handles
/// from the nucleus `Context` immediately after mounting.
///
/// This is the god-object that Phase 7b created `miumiu_bundle::boot` to
/// replace. The new entry point returns a bare [`App`] + fibers; callers
/// pull services on-demand via `app.context().service_key(...)`.
///
/// CoreComposition remains here for Phase 7b compatibility (Runtime::start
/// and daemon still consume it). Phase 7c will remove it.
pub struct CoreComposition {
    pub app: App,
    pub config: Arc<AppConfig>,
    pub paths: Arc<RuntimePaths>,
    pub store: Arc<RuntimeStore>,
    pub context: Arc<crate::runtime::context::ContextCoordinator>,
    pub llm_registry: Arc<LlmRegistry>,
    pub llm_adapters: Arc<LlmAdapterRegistry>,
    pub router: Arc<LlmRouter>,
    pub sandbox: Arc<Sandbox>,
    pub tools: Arc<ToolRegistry>,
    pub metrics: Arc<Metrics>,
    pub runs: Arc<RunEngine>,
    pub subagents: Arc<SubAgentRegistry>,
    pub tasks: Arc<TaskBroker>,
    pub prompts: Arc<PromptRuntime>,
    pub agents: Arc<AgentFactory>,
    pub sessions: Option<Arc<SessionRuntime>>,
    pub skills: Option<Arc<Vec<SkillPackage>>>,
    pub workflows: Option<Arc<WorkflowRunner>>,
    pub(crate) memory: Option<Arc<super::services::MemoryRuntimeServices>>,
    pub(crate) graph: Option<Arc<super::services::GraphRuntimeServices>>,
    #[cfg(test)]
    pub(crate) extensions: Arc<super::services::ExtensionCatalog>,
    pub(crate) mcp: Option<Arc<super::services::McpRuntimeServices>>,
    _fibers: Vec<FiberHandle>,
}

impl CoreComposition {
    pub(crate) async fn start<B: Bundle>(paths: &RuntimePaths) -> anyhow::Result<Self> {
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
        let config = context.service_key(services::CONFIG)?;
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
        let adapters = context.service_key(services::LLM_ADAPTERS)?;
        for route in config.llm.routing.values() {
            validate_route_adapters(route, &adapters)?;
        }
        Ok(Self {
            config,
            paths: context.service_key(services::PATHS)?,
            store: context.service_key(services::STORE)?,
            context: context.service_key(services::CONTEXT)?,
            llm_registry: context.service_key(services::LLM_REGISTRY)?,
            llm_adapters: adapters,
            router: context.service_key(services::LLM_ROUTER)?,
            sandbox: context.service_key(services::SANDBOX)?,
            tools: context.service_key(services::TOOLS)?,
            metrics: context.service_key(services::METRICS)?,
            runs: context.service_key(services::RUNS)?,
            subagents: context.service_key(services::SUBAGENTS)?,
            tasks: context.service_key(services::TASKS)?,
            prompts: context.service_key(services::PROMPTS)?,
            agents: context.service_key(services::AGENTS)?,
            sessions: context.try_service_key(services::SESSIONS),
            skills: context.try_service_key(services::SKILLS),
            workflows: context.try_service_key(services::WORKFLOWS),
            memory: context.try_service_key(services::MEMORY),
            graph: context.try_service_key(services::GRAPH_RUNTIME),
            #[cfg(test)]
            extensions: context.service_key(services::EXTENSIONS)?,
            mcp: context.try_service_key(services::MCP),
            app,
            _fibers: fibers,
        })
    }
}

pub(crate) fn validate_bundle_config<B: Bundle>(config: &AppConfig) -> anyhow::Result<()> {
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

async fn shutdown_after_start_failure(app: &App, error: anyhow::Error) -> anyhow::Error {
    match app.shutdown().await {
        Ok(()) => error,
        Err(shutdown) => anyhow::anyhow!("{error}; startup rollback failed: {shutdown}"),
    }
}

fn validate_route_adapters(
    route: &RouteConfig,
    adapters: &LlmAdapterRegistry,
) -> anyhow::Result<()> {
    let provider = ProviderId::from_route_name(&route.provider)
        .ok_or_else(|| anyhow::anyhow!("unknown LLM provider `{}`", route.provider))?;
    anyhow::ensure!(
        adapters.contains(provider),
        "LLM provider `{provider}` is configured but not compiled into this bundle"
    );
    if let Some(fallback) = &route.fallback {
        validate_route_adapters(fallback, adapters)?;
    }
    Ok(())
}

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

    #[tokio::test]
    async fn unresolved_feature_instances_are_rejected_before_runtime_stores_open() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        let mut profile = DefaultBundle::default_profile();
        profile
            .features
            .iter_mut()
            .find(|instance| instance.feature.as_str() == crate::features::WORKSPACE_READ)
            .unwrap()
            .id = crate::features::FeatureInstanceId::new("project-read").unwrap();
        let config = serde_json::json!({
            "llm": {
                "providers": {"openrouter": {"apiKey":"test","baseUrl":"http://127.0.0.1:1"}},
                "routing": {
                    "chat": {"provider":"openrouter","model":"test/model"},
                    "general": {"provider":"openrouter","model":"test/model"},
                    "memory_dream": {"provider":"openrouter","model":"test/model"},
                    "memory_lawyer": {"provider":"openrouter","model":"test/model"}
                }
            },
            "agents": crate::runtime::config::AgentProfilesConfig::from_profile(profile)
        });
        std::fs::write(&paths.config, config.to_string()).unwrap();
        let result = CoreComposition::start::<DefaultBundle>(&paths).await;
        let error = match result {
            Err(error) => error,
            Ok(core) => {
                core.app.shutdown().await.unwrap();
                panic!("an unmounted feature instance must fail before publishing agents")
            }
        };
        assert!(error.to_string().contains("project-read"), "{error}");
        assert!(!std::path::Path::new(&paths.runtime_store_dir).exists());
        assert!(!std::path::Path::new(&paths.memory_store_dir).exists());
    }

    #[tokio::test]
    async fn default_bundle_starts_and_stops_with_its_builtin_profile() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "test",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "test/model" },
                        "memory_dream": { "provider": "openrouter", "model": "test/model" },
                        "memory_lawyer": { "provider": "openrouter", "model": "test/model" },
                        "general": { "provider": "openrouter", "model": "test/model" }
                    }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::from_profile(
                    DefaultBundle::default_profile()
                )
            })
            .to_string(),
        )
        .unwrap();

        let composition = CoreComposition::start::<DefaultBundle>(&paths)
            .await
            .unwrap();
        assert!(composition.sessions.is_some());
        assert_eq!(
            composition.memory.is_some(),
            DefaultBundle::compiled_features().contains(&crate::features::KNOWLEDGE_MEMORY)
        );
        composition.app.shutdown().await.unwrap();
    }

    /// P0-D regression: the real daemon entry (`Runtime::start::<DefaultBundle>` ->
    /// `CoreComposition::start::<DefaultBundle>`) must publish the durable
    /// working-context store and the shadow-iteration sink. Previously these
    /// plugins lived only in the (unused) miumiu-bundle boot path, so the daemon
    /// started without them.
    #[cfg(feature = "bundle-standard")]
    #[tokio::test]
    async fn default_bundle_mounts_working_context_and_shadow_sink() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": { "apiKey": "test", "baseUrl": "http://127.0.0.1:1" }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "test/model" },
                        "memory_dream": { "provider": "openrouter", "model": "test/model" },
                        "memory_lawyer": { "provider": "openrouter", "model": "test/model" },
                        "general": { "provider": "openrouter", "model": "test/model" }
                    }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::from_profile(
                    DefaultBundle::default_profile()
                )
            })
            .to_string(),
        )
        .unwrap();

        let composition = CoreComposition::start::<DefaultBundle>(&paths)
            .await
            .unwrap();
        let ctx = composition.app.context();

        // The durable, multi-run working-context store is reachable.
        ctx.service_key(plugin_context::WORKING_CONTEXT)
            .expect("DefaultBundle must mount the working-context store");
        // The production shadow-iteration sink is reachable.
        ctx.service_key(plugin_llm::SHADOW_SINK)
            .expect("DefaultBundle must mount the shadow-iteration sink");

        composition.app.shutdown().await.unwrap();
    }

    #[cfg(feature = "bundle-standard")]
    #[tokio::test]
    async fn missing_config_rolls_back_the_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();

        let error = match CoreComposition::start::<StandardBundle>(&paths).await {
            Ok(_) => panic!("missing config must fail startup"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("config stub written"));
    }
}
