use std::sync::Arc;

use nucleus_core::{App, MountSpec, StaticSource};

use crate::llm::providers::LlmAdapterRegistry;
use crate::llm::types::{ProviderId, RouteConfig};
use crate::memory::paths::RuntimePaths;
use crate::runtime::config::AppConfig;
#[cfg(test)]
use crate::runtime::store::RuntimeStore;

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

#[cfg(not(any(
    feature = "bundle-standard",
    feature = "bundle-minimal",
    feature = "bundle-research"
)))]
compile_error!("select exactly one MiuMiu bundle feature");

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

fn catalog<B: Bundle>() -> miumiu_bundle::Catalog<RuntimePaths> {
    let mut plugins = miumiu_bundle::Catalog::new();
    let compiled = B::compiled_features();
    plugins.add("miumiu.config", |paths: &RuntimePaths| {
        Arc::new(ConfigPlugin::new(paths.clone(), B::default_profile()))
    });
    plugins.add("miumiu.state-database", |_| {
        Arc::new(plugin_store::DatabasePlugin::new(|state| {
            Ok(crate::work::validate_existing_storage(state)?)
        }))
    });
    plugins.add("miumiu.runtime-store", |_| Arc::new(StorePlugin));
    plugins.add("miumiu.context", |_| Arc::new(ContextPlugin));
    plugins.add("miumiu.working-context", |_| {
        Arc::new(crate::runtime::context::WorkingContextPlugin)
    });
    plugins.add("miumiu.llm-registry", |_| Arc::new(LlmRegistryPlugin));
    for spec in crate::llm::providers::PROVIDERS {
        if B::compiled_providers().contains(&spec.id) {
            plugins.add(spec.name, move |_| {
                Arc::new(LlmProviderPlugin::new(spec.name, (spec.adapter)()))
            });
        }
    }
    plugins.add("miumiu.llm-router", |_| Arc::new(LlmRouterPlugin));
    plugins.add("miumiu.sandbox", |_| Arc::new(SandboxPlugin));
    plugins.add("miumiu.tool-runtime", |_| Arc::new(ToolRuntimePlugin));
    plugins.add("miumiu.metrics", |_| Arc::new(MetricsPlugin));
    plugins.add("miumiu.runs", |_| Arc::new(RunPlugin));
    plugins.add("miumiu.subagents", |_| Arc::new(SubagentRuntimePlugin));
    plugins.add("miumiu.tasks", |_| Arc::new(TaskRuntimePlugin));
    plugins.add("miumiu.prompts", |_| Arc::new(PromptRuntimePlugin));
    plugins.add("miumiu.agents", |_| Arc::new(AgentRuntimePlugin));
    plugins.add("miumiu.extensions", |_| Arc::new(ExtensionCatalogPlugin));
    #[cfg(feature = "feature-work")]
    if compiled.contains(&crate::features::ORCHESTRATION_WORK) {
        let graph_recovery = compiled.contains(&crate::features::ORCHESTRATION_WORKFLOW);
        plugins.add("miumiu.work", move |_| {
            Arc::new(super::work::WorkPlugin { graph_recovery })
        });
    }
    #[cfg(feature = "feature-workspace-read")]
    if compiled.contains(&crate::features::WORKSPACE_READ) {
        plugins.add("miumiu.feature.workspace-read", |_| {
            Arc::new(WorkspaceReadFeaturePlugin)
        });
    }
    #[cfg(feature = "feature-workspace-write")]
    if compiled.contains(&crate::features::WORKSPACE_WRITE) {
        plugins.add("miumiu.feature.workspace-write", |_| {
            Arc::new(WorkspaceWriteFeaturePlugin)
        });
    }
    #[cfg(feature = "feature-shell")]
    if compiled.contains(&crate::features::PROCESS_SHELL) {
        plugins.add("miumiu.feature.shell", |_| Arc::new(ShellFeaturePlugin));
    }
    #[cfg(feature = "feature-web")]
    if compiled.contains(&crate::features::NETWORK_WEB) {
        plugins.add("miumiu.feature.web", |_| Arc::new(WebFeaturePlugin));
    }
    #[cfg(feature = "feature-memory")]
    if compiled.contains(&crate::features::KNOWLEDGE_MEMORY) {
        plugins.add("miumiu.memory", |_| Arc::new(MemoryPlugin));
    }
    #[cfg(any(
        feature = "feature-workflow",
        feature = "feature-delegate",
        feature = "feature-mcp"
    ))]
    if [
        crate::features::ORCHESTRATION_WORKFLOW,
        crate::features::ORCHESTRATION_DELEGATE,
        crate::features::EXTENSION_MCP,
    ]
    .iter()
    .any(|f| compiled.contains(f))
    {
        plugins.add("miumiu.graph", |_| Arc::new(GraphPlugin));
    }
    #[cfg(feature = "feature-skills")]
    if compiled.contains(&crate::features::EXTENSION_SKILLS) {
        plugins.add("miumiu.feature.skills", |_| Arc::new(SkillsFeaturePlugin));
    }
    #[cfg(feature = "feature-delegate")]
    if compiled.contains(&crate::features::ORCHESTRATION_DELEGATE) {
        plugins.add("miumiu.feature.delegate", |_| {
            Arc::new(DelegateFeaturePlugin)
        });
    }
    #[cfg(feature = "feature-mcp")]
    if compiled.contains(&crate::features::EXTENSION_MCP) {
        plugins.add("miumiu.feature.mcp", |_| Arc::new(McpFeaturePlugin));
    }
    #[cfg(feature = "feature-workflow")]
    if compiled.contains(&crate::features::ORCHESTRATION_WORKFLOW) {
        plugins.add("miumiu.feature.workflow", |_| {
            Arc::new(WorkflowFeaturePlugin)
        });
    }
    plugins.add("miumiu.harness", |_| {
        Arc::new(super::plugins::HarnessPlugin)
    });
    plugins.add("miumiu.sessions", |_| Arc::new(SessionRuntimePlugin));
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
        catalog::<Self>().source(paths)
    }

    fn host_plugins() -> Vec<MountSpec> {
        catalog::<Self>().mounts()
    }

    fn compiled_features() -> &'static [&'static str] {
        &[
            #[cfg(feature = "feature-work")]
            crate::features::ORCHESTRATION_WORK,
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
        crate::llm::providers::COMPILED_PROVIDERS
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
        catalog::<Self>().source(paths)
    }

    fn host_plugins() -> Vec<MountSpec> {
        catalog::<Self>().mounts()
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
        catalog::<Self>().source(paths)
    }

    fn host_plugins() -> Vec<MountSpec> {
        catalog::<Self>().mounts()
    }

    fn compiled_features() -> &'static [&'static str] {
        &[
            #[cfg(feature = "feature-work")]
            crate::features::ORCHESTRATION_WORK,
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

/// A running Nucleus application. Capability instances are owned by their
/// registrations and resolved by consumers using typed service keys.
pub struct CoreComposition {
    pub app: App,
}
impl CoreComposition {
    pub(crate) async fn start<B: Bundle>(paths: &RuntimePaths) -> anyhow::Result<Self> {
        miumiu_bundle::boot(
            B::source(paths.clone()),
            B::host_plugins(),
            |ctx| {
                let config = ctx.service_key(services::CONFIG)?;
                validate_bundle_config::<B>(&config)
            },
            |app| {
                let ctx = app.context();
                let config = ctx.service_key(services::CONFIG)?;
                let adapters = ctx.service_key(services::LLM_ADAPTERS)?;
                for route in config.llm.routing.values() {
                    validate_route_adapters(route, &adapters)?;
                }
                Ok(Self { app })
            },
        )
        .await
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
    async fn unknown_work_storage_is_rejected_before_context_recovery_even_without_work_grants() {
        for future_inbox in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
            paths.bootstrap_directories().unwrap();
            let profile = crate::features::legacy_profile(DefaultBundle::name()).unwrap();
            assert!(!profile
                .snapshot()
                .unwrap()
                .contains_feature_id(crate::features::ORCHESTRATION_WORK));
            let route = serde_json::json!({"provider":"openrouter","model":"test/model"});
            std::fs::write(&paths.config, serde_json::json!({
                "agents":crate::runtime::config::AgentProfilesConfig::from_profile(profile),
                "llm":{"providers":{"openrouter":{"apiKey":"test","baseUrl":"http://127.0.0.1:1"}},
                    "routing":{"chat":route,"general":route,"memory_dream":route,"memory_lawyer":route}}
            }).to_string()).unwrap();
            let state = RuntimeStore::open(&paths.runtime_store_dir).unwrap();
            let header = serde_json::json!({"version":if future_inbox {1} else {u32::MAX},"owner":"local-user"});
            state
                .state()
                .put("runtime.work_v1", "meta/schema", header.clone())
                .unwrap();
            if future_inbox {
                // Future formats need not preserve the current metadata shape.
                state
                    .state()
                    .put(
                        "runtime.work_inbox_v1",
                        "meta",
                        serde_json::json!({"version":2,"futureLayout":true}),
                    )
                    .unwrap();
            }
            drop(state);
            let error = match CoreComposition::start::<DefaultBundle>(&paths).await {
                Err(error) => error,
                Ok(core) => {
                    core.app.shutdown().await.unwrap();
                    panic!("future work data must reject startup");
                }
            };
            assert!(
                error.to_string().contains(if future_inbox {
                    "work schema 2 is unsupported"
                } else {
                    "work schema 4294967295 is unsupported"
                }),
                "{error}"
            );
            assert!(
                !std::path::Path::new(&paths.memory_store_dir).exists(),
                "context must not open before work compatibility is known"
            );
            let state = RuntimeStore::open(&paths.runtime_store_dir).unwrap();
            let unchanged = state
                .state()
                .get("runtime.work_v1", "meta/schema")
                .unwrap()
                .unwrap();
            assert_eq!(unchanged.value, header);
            assert_eq!(unchanged.revision, 1);
            assert!(state
                .state()
                .get("runtime.work_v1", "meta/dispatch_indices_v2")
                .unwrap()
                .is_none());
        }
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
        assert!(composition
            .app
            .context()
            .try_service_key(services::SESSIONS)
            .is_some());
        assert_eq!(
            composition
                .app
                .context()
                .try_service_key(services::WORK)
                .is_some(),
            DefaultBundle::default_profile()
                .snapshot()
                .unwrap()
                .contains_feature_id(crate::features::ORCHESTRATION_WORK)
        );
        assert_eq!(
            composition
                .app
                .context()
                .try_service_key(services::MEMORY)
                .is_some(),
            DefaultBundle::compiled_features().contains(&crate::features::KNOWLEDGE_MEMORY)
        );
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
