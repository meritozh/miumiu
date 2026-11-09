use std::sync::{Arc, OnceLock};

use nucleus_core::{Context, Error, Plugin};

use crate::agent::factory::AgentFactory;
#[cfg(feature = "feature-web")]
use crate::agent::prompt::WEB_PROMPT_GUIDANCE;
use crate::agent::prompt::{format_standing_orders, system_prompt, PromptRuntime, PromptTarget};
use crate::agent::subagent::SubAgentRegistry;
#[cfg(feature = "feature-web")]
use crate::features::NETWORK_WEB;
#[cfg(feature = "feature-delegate")]
use crate::features::ORCHESTRATION_DELEGATE;
#[cfg(feature = "feature-shell")]
use crate::features::PROCESS_SHELL;
#[cfg(feature = "feature-workspace-read")]
use crate::features::WORKSPACE_READ;
#[cfg(feature = "feature-workspace-write")]
use crate::features::WORKSPACE_WRITE;
use crate::features::{FeatureId, FeatureScopeId};
#[cfg(feature = "provider-anthropic")]
use crate::llm::providers::AnthropicAdapter;
#[cfg(feature = "provider-codex")]
use crate::llm::providers::CodexAdapter;
#[cfg(feature = "provider-deepseek")]
use crate::llm::providers::DeepSeekAdapter;
#[cfg(feature = "provider-openai")]
use crate::llm::providers::OpenAiAdapter;
#[cfg(feature = "provider-openrouter")]
use crate::llm::providers::OpenRouterAdapter;
#[cfg(feature = "provider-zai")]
use crate::llm::providers::ZAiAdapter;
#[cfg(feature = "provider-zai-anthropic")]
use crate::llm::providers::ZAiAnthropicAdapter;
use crate::llm::providers::{LlmAdapter, LlmAdapterRegistry};
use crate::llm::registry::Registry as LlmRegistry;
use crate::llm::router::LlmRouter;
#[cfg(feature = "feature-mcp")]
use crate::mcp::bridge::McpToolBridge;
#[cfg(feature = "feature-mcp")]
use crate::mcp::client::{McpClientManager, McpServerConfig};
#[cfg(feature = "feature-memory")]
use crate::memory::inference::LlmMemoryInference;
use crate::memory::paths::RuntimePaths;
#[cfg(feature = "feature-memory")]
use crate::memory::system::AssistantMemory;
use crate::runtime::chat_runtime::{SessionRuntime, SessionRuntimeDependencies};
use crate::runtime::config::LoadConfigResult;
use crate::runtime::graph::ToolContract;
#[cfg(any(
    feature = "feature-delegate",
    feature = "feature-mcp",
    feature = "feature-workflow"
))]
use crate::runtime::graph::{GraphEngine, GraphStore, LlmGraphPlanner, RuntimeGraphExecutor};
use crate::runtime::metrics::Metrics;
use crate::runtime::run::RunEngine;
use crate::runtime::store::RuntimeStore;
use crate::runtime::task_broker::TaskBroker;
use crate::tools::registry::ToolRegistry;
use crate::tools::sandbox::{Sandbox, SandboxLimits};
#[cfg(feature = "feature-workflow")]
use crate::workflow::{WorkflowRunner, WorkflowRuntimeDependencies};

use super::services;

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

fn config_dependency() -> &'static [String] {
    static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
    DEPENDENCIES.get_or_init(|| vec![services::CONFIG.name().to_string()])
}

fn config_and_paths_dependencies() -> &'static [String] {
    static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
    DEPENDENCIES.get_or_init(|| {
        vec![
            services::CONFIG.name().to_string(),
            services::PATHS.name().to_string(),
        ]
    })
}

pub struct ConfigPlugin {
    paths: RuntimePaths,
    default_profile: crate::features::FeatureProfile,
}

impl ConfigPlugin {
    pub fn new(paths: RuntimePaths, default_profile: crate::features::FeatureProfile) -> Self {
        Self {
            paths,
            default_profile,
        }
    }
}

#[async_trait::async_trait]
impl Plugin for ConfigPlugin {
    fn name(&self) -> &str {
        "miumiu.config"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = match crate::runtime::config::load_config_for_profile(
            &self.paths,
            &self.default_profile,
        )
        .map_err(|error| apply_error(self.name(), error))?
        {
            LoadConfigResult::Ok(config) => Arc::new(*config),
            LoadConfigResult::StubWritten { path } => {
                return Err(apply_error(
                    self.name(),
                    format!("config stub written at {path}; configure a provider and restart"),
                ))
            }
        };
        ctx.provide_key(services::PATHS, Arc::new(self.paths.clone()))
            .await?;
        ctx.provide_key(services::CONFIG, config).await
    }
}

pub struct StorePlugin;

#[async_trait::async_trait]
impl Plugin for StorePlugin {
    fn name(&self) -> &str {
        "miumiu.runtime-store"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| vec![services::PATHS.name().to_string()])
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let paths = ctx.service_key(services::PATHS)?;
        let store = RuntimeStore::open(&paths.runtime_store_dir)
            .map_err(|error| apply_error(self.name(), error))?;
        crate::work::validate_existing_storage(store.state())
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.provide_key(services::STORE, Arc::new(store)).await
    }
}

pub struct LlmRegistryPlugin;

/// Original history belongs to every session; knowledge tool visibility is
/// controlled separately by its feature profile.
pub struct ContextPlugin;

#[async_trait::async_trait]
impl Plugin for ContextPlugin {
    fn name(&self) -> &str {
        "miumiu.context"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::PATHS.name().to_string(),
                services::STORE.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let paths = ctx.service_key(services::PATHS)?;
        let store = ctx.service_key(services::STORE)?;
        let database = match std::fs::symlink_metadata(&paths.memory_store_dir) {
            Ok(_) => mmdb::native_memory::MemoryDatabase::open_context(&paths.memory_store_dir),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                mmdb::native_memory::MemoryDatabase::create_context(&paths.memory_store_dir)
            }
            Err(error) => return Err(apply_error(self.name(), error)),
        }
        .map_err(|error| apply_error(self.name(), error))?;
        let coordinator =
            crate::runtime::context::ContextCoordinator::new(Arc::new(database), store)
                .map_err(|error| apply_error(self.name(), error))?;
        coordinator
            .recover_pending()
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.provide_key(services::CONTEXT, coordinator).await
    }
}

#[async_trait::async_trait]
impl Plugin for LlmRegistryPlugin {
    fn name(&self) -> &str {
        "miumiu.llm-registry"
    }

    fn inject(&self) -> &[String] {
        config_and_paths_dependencies()
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let paths = ctx.service_key(services::PATHS)?;
        let catalog = crate::llm::catalog::load_catalog(&paths)
            .map_err(|error| apply_error(self.name(), error))?;
        let registry = Arc::new(
            LlmRegistry::build(catalog, &config.llm)
                .map_err(|error| apply_error(self.name(), error))?,
        );
        ctx.provide_key(services::LLM_REGISTRY, registry).await?;
        ctx.provide_key(services::LLM_ADAPTERS, Arc::new(LlmAdapterRegistry::new()))
            .await
    }
}

pub struct LlmProviderPlugin {
    name: &'static str,
    adapter: Arc<dyn LlmAdapter>,
}

impl LlmProviderPlugin {
    #[cfg(feature = "provider-codex")]
    pub fn codex() -> Self {
        Self::new("miumiu.provider.codex", Arc::new(CodexAdapter))
    }

    #[cfg(feature = "provider-anthropic")]
    pub fn anthropic() -> Self {
        Self::new("miumiu.provider.anthropic", Arc::new(AnthropicAdapter))
    }

    #[cfg(feature = "provider-openai")]
    pub fn openai() -> Self {
        Self::new("miumiu.provider.openai", Arc::new(OpenAiAdapter))
    }

    #[cfg(feature = "provider-openrouter")]
    pub fn openrouter() -> Self {
        Self::new("miumiu.provider.openrouter", Arc::new(OpenRouterAdapter))
    }

    #[cfg(feature = "provider-deepseek")]
    pub fn deepseek() -> Self {
        Self::new("miumiu.provider.deepseek", Arc::new(DeepSeekAdapter))
    }

    #[cfg(feature = "provider-zai")]
    pub fn zai() -> Self {
        Self::new("miumiu.provider.zai", Arc::new(ZAiAdapter))
    }

    #[cfg(feature = "provider-zai-anthropic")]
    pub fn zai_anthropic() -> Self {
        Self::new(
            "miumiu.provider.zai-anthropic",
            Arc::new(ZAiAnthropicAdapter),
        )
    }

    fn new(name: &'static str, adapter: Arc<dyn LlmAdapter>) -> Self {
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
        DEPENDENCIES.get_or_init(|| vec![services::LLM_ADAPTERS.name().to_string()])
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let adapters = ctx.service_key(services::LLM_ADAPTERS)?;
        let registration = adapters
            .register(self.adapter.clone())
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.effect_fn(move || async move {
            drop(registration);
        });
        Ok(())
    }
}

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
                services::LLM_REGISTRY.name().to_string(),
                services::LLM_ADAPTERS.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let registry = ctx.service_key(services::LLM_REGISTRY)?;
        let adapters = ctx.service_key(services::LLM_ADAPTERS)?;
        ctx.provide_key(
            services::LLM_ROUTER,
            Arc::new(LlmRouter::with_adapters(registry, adapters)),
        )
        .await
    }
}

pub struct SandboxPlugin;

#[async_trait::async_trait]
impl Plugin for SandboxPlugin {
    fn name(&self) -> &str {
        "miumiu.sandbox"
    }

    fn inject(&self) -> &[String] {
        config_dependency()
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let root = match config.workspace_root.as_deref() {
            Some(path) => std::path::PathBuf::from(path),
            None => std::env::current_dir().map_err(|error| apply_error(self.name(), error))?,
        };
        let sandbox = Sandbox::new(root, SandboxLimits::default())
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.provide_key(services::SANDBOX, sandbox).await
    }
}

pub struct ToolRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for ToolRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.tool-runtime"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(services::TOOLS, Arc::new(ToolRegistry::new()))
            .await
    }
}

pub struct MetricsPlugin;

#[async_trait::async_trait]
impl Plugin for MetricsPlugin {
    fn name(&self) -> &str {
        "miumiu.metrics"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(services::METRICS, Arc::new(Metrics::new()))
            .await
    }
}

pub struct RunPlugin;

#[async_trait::async_trait]
impl Plugin for RunPlugin {
    fn name(&self) -> &str {
        "miumiu.runs"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::STORE.name().to_string(),
                services::CONTEXT.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let store = ctx.service_key(services::STORE)?;
        // Catalog migration must precede chat recovery; otherwise legacy work
        // originals could acquire an ordinary-chat claim before WorkPlugin.
        #[cfg(feature = "feature-work")]
        crate::work::WorkContext::prepare_session_ownership(
            &store,
            &ctx.service_key(services::CONTEXT)?.database,
            "local-user",
        )
        .map_err(|error| apply_error(self.name(), error))?;
        let runs = Arc::new(RunEngine::new(store));
        let recovery = runs
            .recover_incomplete()
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        // Run status must be settled before native recovery examines dispatches.
        // This also repairs result projections and pending action completions.
        let native_recovery = ctx
            .service_key(services::CONTEXT)?
            .recover_interrupted()
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        if recovery.runs > 0
            || recovery.steps > 0
            || recovery.chat_turns > 0
            || recovery.conversation_turns > 0
            || native_recovery > 0
        {
            tracing::warn!(
                runs = recovery.runs,
                steps = recovery.steps,
                chat_turns = recovery.chat_turns,
                conversation_turns = recovery.conversation_turns,
                native_operations = native_recovery,
                "recovered incomplete executions"
            );
        }
        ctx.provide_key(services::RUNS, runs).await
    }
}

pub struct SubagentRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for SubagentRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.subagents"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(services::SUBAGENTS, Arc::new(SubAgentRegistry::new()))
            .await
    }
}

#[cfg(feature = "feature-memory")]
pub struct MemoryPlugin;

#[cfg(feature = "feature-memory")]
#[async_trait::async_trait]
impl Plugin for MemoryPlugin {
    fn name(&self) -> &str {
        "miumiu.memory"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::PATHS.name().to_string(),
                services::STORE.name().to_string(),
                services::CONTEXT.name().to_string(),
                services::RUNS.name().to_string(),
                services::TOOLS.name().to_string(),
                services::LLM_ROUTER.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let store = ctx.service_key(services::STORE)?;
        let router = ctx.service_key(services::LLM_ROUTER)?;
        let coordinator = ctx.service_key(services::CONTEXT)?;
        let tools = ctx.service_key(services::TOOLS)?;
        let registration = tools
            .register_scoped(tools.scope_for_component(ctx.scope()), coordinator.tool())
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.effect_fn(move || async move {
            drop(registration);
        });
        let inference = Arc::new(
            LlmMemoryInference::from_config(router, &config.llm)
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let bootstrap = AssistantMemory::bootstrap_with_inference(
            coordinator.database.clone(),
            store,
            inference,
        );
        let report = bootstrap
            .memory
            .drain(std::time::Duration::ZERO)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        if report.pending_jobs > 0 {
            tracing::info!(
                accepted_jobs = report.accepted_jobs,
                pending_jobs = report.pending_jobs,
                "reconciled memory turn boundaries; projection work remains durable"
            );
        }
        let (wakeup_tx, wakeup_rx) = tokio::sync::mpsc::channel(1);
        let worker = tokio::spawn(crate::runtime::chat_runtime::memory_worker_loop(
            bootstrap.memory.clone(),
            wakeup_rx,
        ));
        let _ = wakeup_tx.try_send(());
        let memory = bootstrap.memory.clone();
        ctx.try_effect_fn(move || async move {
            worker.abort();
            match worker.await {
                Ok(()) => {}
                Err(error) if error.is_cancelled() => {}
                Err(error) => return Err(format!("memory worker failed: {error}")),
            }
            memory
                .drain(std::time::Duration::from_secs(10))
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        ctx.provide_key(
            services::MEMORY,
            Arc::new(services::MemoryRuntimeServices {
                memory: bootstrap.memory,
                runtime: bootstrap.runtime,
                operator: bootstrap.operator,
                wakeup_tx,
            }),
        )
        .await
    }
}

#[cfg(any(
    feature = "feature-delegate",
    feature = "feature-mcp",
    feature = "feature-workflow"
))]
pub struct GraphPlugin;

#[cfg(any(
    feature = "feature-delegate",
    feature = "feature-mcp",
    feature = "feature-workflow"
))]
#[async_trait::async_trait]
impl Plugin for GraphPlugin {
    fn name(&self) -> &str {
        "miumiu.graph"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::STORE.name().to_string(),
                services::LLM_ROUTER.name().to_string(),
                services::TOOLS.name().to_string(),
                services::MEMORY.name().to_string(),
                services::CONTEXT.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let features = Arc::new(
            config
                .agents
                .default_snapshot()
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let store = ctx.service_key(services::STORE)?;
        let router = ctx.service_key(services::LLM_ROUTER)?;
        let tools = ctx.service_key(services::TOOLS)?;
        let memory = ctx.service_key(services::MEMORY)?;
        let coordinator = ctx.service_key(services::CONTEXT)?;
        let executor = Arc::new(
            RuntimeGraphExecutor::new(
                tools.clone(),
                router.clone(),
                memory.runtime.clone(),
                FeatureScopeId::GLOBAL,
                features.clone(),
            )
            .with_context(coordinator.clone()),
        );
        let engine = Arc::new(
            GraphEngine::new(GraphStore::new(store), executor)
                .with_feature_snapshot(features.clone())
                .with_context(coordinator.clone())
                .with_planner(Arc::new(
                    LlmGraphPlanner::new(router).with_context(coordinator),
                )),
        );
        engine
            .set_tool_snapshot(tools.generation(), tool_contracts(&tools, &features)?)
            .await;
        let recovery = engine
            .recover_incomplete()
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        #[cfg(not(feature = "feature-workflow"))]
        let _ = recovery;
        ctx.provide_key(
            services::GRAPH_RUNTIME,
            Arc::new(services::GraphRuntimeServices {
                engine,
                #[cfg(feature = "feature-workflow")]
                recovery,
            }),
        )
        .await
    }
}

pub(crate) fn tool_contracts(
    registry: &ToolRegistry,
    features: &crate::features::FeatureSnapshot,
) -> nucleus_core::Result<Vec<ToolContract>> {
    registry
        .snapshot(FeatureScopeId::GLOBAL, features)
        .list_tools()
        .into_iter()
        .map(|tool| {
            let schema_hash = crate::runtime::graph::runtime_executor::tool_contract_schema_hash(
                &tool.input_schema,
                &tool.output_schema,
                tool.effect,
            )
            .map_err(|error| apply_error("miumiu.graph", error))?;
            Ok(ToolContract {
                name: tool.name,
                feature: tool.feature,
                description: tool.description,
                input_schema: tool.input_schema,
                output_schema: tool.output_schema,
                schema_hash: Some(schema_hash),
                effect_class: tool.effect.effect_class,
                supports_idempotency: tool.effect.supports_idempotency_key,
            })
        })
        .collect()
}

#[cfg(any(
    feature = "feature-workspace-read",
    feature = "feature-workspace-write",
    feature = "feature-shell"
))]
fn tool_feature_dependencies() -> &'static [String] {
    static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
    DEPENDENCIES.get_or_init(|| {
        vec![
            services::TOOLS.name().to_string(),
            services::SANDBOX.name().to_string(),
        ]
    })
}

#[cfg(any(
    feature = "feature-workspace-read",
    feature = "feature-workspace-write",
    feature = "feature-shell",
    feature = "feature-web"
))]
async fn register_feature_tools(
    ctx: &Context,
    feature: &str,
    definitions: Vec<crate::tools::types::Tool>,
) -> nucleus_core::Result<()> {
    let registry = ctx.service_key(services::TOOLS)?;
    let feature = FeatureId::new(feature).map_err(|error| apply_error("feature", error))?;
    let mut registrations = Vec::new();
    for tool in definitions
        .into_iter()
        .filter(|tool| tool.feature == feature)
    {
        registrations.push(
            registry
                .register_scoped(registry.scope_for_component(ctx.scope()), tool)
                .map_err(|error| apply_error("tool feature", error))?,
        );
    }
    ctx.effect_fn(move || async move {
        drop(registrations);
    });
    Ok(())
}

#[cfg(feature = "feature-workspace-read")]
pub struct WorkspaceReadFeaturePlugin;

#[cfg(feature = "feature-workspace-read")]
#[async_trait::async_trait]
impl Plugin for WorkspaceReadFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.workspace-read"
    }

    fn inject(&self) -> &[String] {
        tool_feature_dependencies()
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let sandbox = ctx.service_key(services::SANDBOX)?;
        register_feature_tools(
            &ctx,
            WORKSPACE_READ,
            crate::tools::implementations::file_tools::file_tools(sandbox),
        )
        .await
    }
}

#[cfg(feature = "feature-workspace-write")]
pub struct WorkspaceWriteFeaturePlugin;

#[cfg(feature = "feature-workspace-write")]
#[async_trait::async_trait]
impl Plugin for WorkspaceWriteFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.workspace-write"
    }

    fn inject(&self) -> &[String] {
        tool_feature_dependencies()
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let sandbox = ctx.service_key(services::SANDBOX)?;
        register_feature_tools(
            &ctx,
            WORKSPACE_WRITE,
            crate::tools::implementations::file_tools::file_tools(sandbox),
        )
        .await
    }
}

#[cfg(feature = "feature-shell")]
pub struct ShellFeaturePlugin;

#[cfg(feature = "feature-shell")]
#[async_trait::async_trait]
impl Plugin for ShellFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.shell"
    }

    fn inject(&self) -> &[String] {
        tool_feature_dependencies()
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let sandbox = ctx.service_key(services::SANDBOX)?;
        register_feature_tools(
            &ctx,
            PROCESS_SHELL,
            vec![crate::tools::implementations::shell_tools::shell_tool(
                sandbox,
            )],
        )
        .await
    }
}

#[cfg(feature = "feature-web")]
pub struct WebFeaturePlugin;

#[cfg(feature = "feature-web")]
#[async_trait::async_trait]
impl Plugin for WebFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.web"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| vec![services::TOOLS.name().to_string()])
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        register_feature_tools(
            &ctx,
            NETWORK_WEB,
            crate::tools::implementations::search_tools::search_tools(),
        )
        .await
    }
}

pub struct TaskRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for TaskRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.tasks"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(services::TASKS, Arc::new(TaskBroker::new()))
            .await
    }
}

pub struct AgentRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for AgentRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.agents"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::LLM_ROUTER.name().to_string(),
                services::TOOLS.name().to_string(),
                services::PROMPTS.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let router = ctx.service_key(services::LLM_ROUTER)?;
        let tools = ctx.service_key(services::TOOLS)?;
        let prompts = ctx.service_key(services::PROMPTS)?;
        let features = Arc::new(
            config
                .agents
                .default_snapshot()
                .map_err(|error| apply_error(self.name(), error))?,
        );
        ctx.provide_key(
            services::AGENTS,
            Arc::new(AgentFactory::new(
                router,
                tools,
                prompts,
                features,
                config.agents.run_budget.to_runtime(),
            )),
        )
        .await
    }
}

pub struct PromptRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for PromptRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.prompts"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::SANDBOX.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let sandbox = ctx.service_key(services::SANDBOX)?;
        let prompts = Arc::new(PromptRuntime::new());
        let mut registrations = Vec::new();
        registrations.push(
            prompts
                .register(
                    FeatureScopeId::GLOBAL,
                    "core/persona",
                    0,
                    PromptTarget::System,
                    None,
                    |_| system_prompt(""),
                )
                .map_err(|error| apply_error(self.name(), error))?,
        );
        #[cfg(feature = "feature-web")]
        registrations.push(
            prompts
                .register(
                    FeatureScopeId::GLOBAL,
                    "feature/web-guidance",
                    20,
                    PromptTarget::System,
                    Some(FeatureId::new(NETWORK_WEB).expect("static feature id is valid")),
                    |_| WEB_PROMPT_GUIDANCE.to_string(),
                )
                .map_err(|error| apply_error(self.name(), error))?,
        );
        #[cfg(feature = "feature-memory")]
        registrations.push(
            prompts
                .register(
                    FeatureScopeId::GLOBAL,
                    "feature/context-guidance",
                    25,
                    PromptTarget::System,
                    Some(
                        FeatureId::new(crate::features::KNOWLEDGE_MEMORY)
                            .expect("static feature id"),
                    ),
                    |_| crate::agent::prompt::CONTEXT_PROMPT_GUIDANCE.to_string(),
                )
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let standing_orders = format_standing_orders(&config.standing_orders);
        registrations.push(
            prompts
                .register(
                    FeatureScopeId::GLOBAL,
                    "core/standing-orders",
                    10,
                    PromptTarget::System,
                    None,
                    move |_| standing_orders.clone(),
                )
                .map_err(|error| apply_error(self.name(), error))?,
        );
        registrations.push(
            prompts
                .register(
                    FeatureScopeId::GLOBAL,
                    "context/time",
                    0,
                    PromptTarget::Ephemeral,
                    None,
                    |_| {
                        format!(
                            "Context:\n- Current time: {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S %Z")
                        )
                    },
                )
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let workspace = sandbox.root().to_string_lossy().to_string();
        registrations.push(
            prompts
                .register(
                    FeatureScopeId::GLOBAL,
                    "context/workspace",
                    10,
                    PromptTarget::Ephemeral,
                    None,
                    move |_| format!("Context:\n- Workspace: {workspace}"),
                )
                .map_err(|error| apply_error(self.name(), error))?,
        );
        ctx.effect_fn(move || async move {
            drop(registrations);
        });
        ctx.provide_key(services::PROMPTS, prompts).await
    }
}

pub struct ExtensionCatalogPlugin;

#[async_trait::async_trait]
impl Plugin for ExtensionCatalogPlugin {
    fn name(&self) -> &str {
        "miumiu.extensions"
    }

    fn inject(&self) -> &[String] {
        config_and_paths_dependencies()
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let paths = ctx.service_key(services::PATHS)?;
        let config_dir = std::path::Path::new(&paths.config)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let report = crate::plugins::load_plugin_paths(
            &config.plugins.paths,
            config_dir,
            std::path::Path::new(&paths.plugins_data_dir),
        );
        for diagnostic in &report.diagnostics {
            tracing::warn!(
                plugin = diagnostic.plugin.as_deref().unwrap_or("unknown"),
                component = %diagnostic.component,
                path = %diagnostic.path,
                "extension package diagnostic: {}",
                diagnostic.error
            );
        }
        ctx.provide_key(
            services::EXTENSIONS,
            Arc::new(services::ExtensionCatalog {
                #[cfg(test)]
                packages: report.plugins,
                #[cfg(feature = "feature-skills")]
                skills: report.skills,
                #[cfg(feature = "feature-mcp")]
                mcp_servers: report.mcp_servers,
            }),
        )
        .await
    }
}

#[cfg(feature = "feature-skills")]
pub struct SkillsFeaturePlugin;

#[cfg(feature = "feature-skills")]
#[async_trait::async_trait]
impl Plugin for SkillsFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.skills"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::PATHS.name().to_string(),
                services::STORE.name().to_string(),
                services::TOOLS.name().to_string(),
                services::EXTENSIONS.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let paths = ctx.service_key(services::PATHS)?;
        let store = ctx.service_key(services::STORE)?;
        let tools = ctx.service_key(services::TOOLS)?;
        let extensions = ctx.service_key(services::EXTENSIONS)?;
        let roots = if config.skills.roots.is_empty() {
            vec![paths.skills_dir.clone()]
        } else {
            config.skills.roots.clone()
        };
        let report = crate::skills::load_skill_roots(&roots);
        for diagnostic in &report.diagnostics {
            tracing::warn!(
                path = %diagnostic.path,
                "skill package diagnostic: {}",
                diagnostic.error
            );
        }
        let mut packages = report.packages;
        packages.extend(extensions.skills.clone());
        crate::skills::disambiguate_skill_invocations(&mut packages);
        let registrations = crate::skills::register_skill_tools(
            &packages,
            &tools,
            tools.scope_for_component(ctx.scope()),
        )
        .map_err(|error| apply_error(self.name(), error))?;
        if let Some(graph) = ctx.try_service_key(services::GRAPH_RUNTIME) {
            let features = config
                .agents
                .default_snapshot()
                .map_err(|error| apply_error(self.name(), error))?;
            graph
                .engine
                .set_tool_snapshot(tools.generation(), tool_contracts(&tools, &features)?)
                .await;
        }
        ctx.effect_fn(move || async move {
            drop(registrations);
        });
        store
            .upsert_skill_packages(&packages)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.provide_key(services::SKILLS, Arc::new(packages)).await
    }
}

#[cfg(feature = "feature-delegate")]
pub struct DelegateFeaturePlugin;

#[cfg(feature = "feature-delegate")]
#[async_trait::async_trait]
impl Plugin for DelegateFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.delegate"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::TOOLS.name().to_string(),
                services::SUBAGENTS.name().to_string(),
                services::GRAPH_RUNTIME.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let tools = ctx.service_key(services::TOOLS)?;
        let subagents = ctx.service_key(services::SUBAGENTS)?;
        let graph = ctx.service_key(services::GRAPH_RUNTIME)?;
        let tool = crate::tools::implementations::delegate_tool::build_delegate_tool(
            graph.engine.clone(),
            subagents,
            crate::agent::prompt::configured_system_prompt(&config.standing_orders),
        );
        debug_assert_eq!(
            tool.feature,
            FeatureId::new(ORCHESTRATION_DELEGATE).expect("static feature id is valid")
        );
        let registration = tools
            .register_scoped(tools.scope_for_component(ctx.scope()), tool)
            .map_err(|error| apply_error(self.name(), error))?;
        let features = config
            .agents
            .default_snapshot()
            .map_err(|error| apply_error(self.name(), error))?;
        graph
            .engine
            .set_tool_snapshot(tools.generation(), tool_contracts(&tools, &features)?)
            .await;
        ctx.effect_fn(move || async move {
            drop(registration);
        });
        Ok(())
    }
}

#[cfg(feature = "feature-mcp")]
pub struct McpFeaturePlugin;

#[cfg(feature = "feature-mcp")]
#[async_trait::async_trait]
impl Plugin for McpFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.mcp"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::STORE.name().to_string(),
                services::TOOLS.name().to_string(),
                services::EXTENSIONS.name().to_string(),
                services::GRAPH_RUNTIME.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let store = ctx.service_key(services::STORE)?;
        let tools = ctx.service_key(services::TOOLS)?;
        let extensions = ctx.service_key(services::EXTENSIONS)?;
        let graph = ctx.service_key(services::GRAPH_RUNTIME)?;
        let features = Arc::new(
            config
                .agents
                .default_snapshot()
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let manager = Arc::new(McpClientManager::new());
        let mut servers = extensions.mcp_servers.clone();
        for (name, server) in &config.mcp.servers {
            if servers
                .insert(name.clone(), McpServerConfig::Stdio(server.clone()))
                .is_some()
            {
                return Err(apply_error(
                    self.name(),
                    format!("duplicate MCP server id `{name}`"),
                ));
            }
        }
        let attempts = servers.iter().map(|(name, server)| {
            let manager = manager.clone();
            let name = name.clone();
            let server = server.clone();
            async move { (name.clone(), manager.connect(&name, &server).await) }
        });
        if let Ok(results) = tokio::time::timeout(
            std::time::Duration::from_secs(35),
            futures::future::join_all(attempts),
        )
        .await
        {
            for (name, result) in results {
                if let Err(error) = result {
                    tracing::warn!(server = %name, "MCP connection failed: {error}");
                }
            }
        }
        store
            .upsert_mcp_statuses(&manager.get_statuses().await)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        store
            .upsert_mcp_tools(&manager.list_tools().await)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        let bridge = Arc::new(McpToolBridge::new(
            manager.clone(),
            tools.scope_for_component(ctx.scope()),
        ));
        bridge
            .reconcile(&tools)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        graph
            .engine
            .set_tool_snapshot(tools.generation(), tool_contracts(&tools, &features)?)
            .await;

        let reconnect_manager = manager.clone();
        let reconnect_bridge = bridge.clone();
        let reconnect_tools = tools.clone();
        let reconnect_graph = graph.engine.clone();
        let reconnect_features = features.clone();
        let reconnect = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.tick().await;
            loop {
                interval.tick().await;
                let reconnected = reconnect_manager.reconnect_failed().await;
                match reconnect_bridge.reconcile(&reconnect_tools).await {
                    Ok(changes) if changes.changed() => {
                        if let Ok(contracts) = tool_contracts(&reconnect_tools, &reconnect_features)
                        {
                            reconnect_graph
                                .set_tool_snapshot(reconnect_tools.generation(), contracts)
                                .await;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!("failed to reconcile MCP tools: {error}"),
                }
                if !reconnected.is_empty() {
                    tracing::info!(servers = reconnected.len(), "MCP servers reconnected");
                }
            }
        });
        let dispose_manager = manager.clone();
        ctx.try_effect_fn(move || async move {
            reconnect.abort();
            let _ = reconnect.await;
            dispose_manager
                .disconnect_all()
                .await
                .map_err(|error| error.to_string())
        });
        ctx.provide_key(
            services::MCP,
            Arc::new(services::McpRuntimeServices {
                manager,
                plugin_servers: Arc::new(extensions.mcp_servers.clone()),
                bridge,
            }),
        )
        .await
    }
}

#[cfg(feature = "feature-workflow")]
pub struct WorkflowFeaturePlugin;

#[cfg(feature = "feature-workflow")]
#[async_trait::async_trait]
impl Plugin for WorkflowFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.workflow"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::PATHS.name().to_string(),
                services::STORE.name().to_string(),
                services::TOOLS.name().to_string(),
                services::LLM_ROUTER.name().to_string(),
                services::MEMORY.name().to_string(),
                services::CONTEXT.name().to_string(),
                services::GRAPH_RUNTIME.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let paths = ctx.service_key(services::PATHS)?;
        let store = ctx.service_key(services::STORE)?;
        let tools = ctx.service_key(services::TOOLS)?;
        let router = ctx.service_key(services::LLM_ROUTER)?;
        let memory = ctx.service_key(services::MEMORY)?;
        let graph = ctx.service_key(services::GRAPH_RUNTIME)?;
        let features = Arc::new(
            config
                .agents
                .default_snapshot()
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let workflow_paths = if config.workflows.paths.is_empty() {
            vec![paths.workflows_dir.clone()]
        } else {
            config.workflows.paths.clone()
        };
        let runner = Arc::new(
            WorkflowRunner::load(
                &workflow_paths,
                WorkflowRuntimeDependencies {
                    store,
                    registry: tools,
                    router,
                    graph_engine: graph.engine.clone(),
                    memory: memory.runtime.clone(),
                    context: Some(ctx.service_key(services::CONTEXT)?),
                    feature_scope: FeatureScopeId::GLOBAL,
                    feature_snapshot: features,
                },
            )
            .await
            .map_err(|error| apply_error(self.name(), error))?,
        );
        for diagnostic in runner.diagnostics() {
            tracing::warn!("workflow diagnostic: {diagnostic}");
        }
        // Runtime starts recovery drivers after all feature tools and durable
        // action bindings have been restored and their final snapshot published.
        let dispose_runner = runner.clone();
        ctx.effect_fn(move || async move {
            dispose_runner.wait_for_idle_drivers().await;
        });
        ctx.provide_key(services::WORKFLOWS, runner).await
    }
}

pub struct SessionRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for SessionRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.sessions"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().to_string(),
                services::STORE.name().to_string(),
                services::CONTEXT.name().to_string(),
                services::RUNS.name().to_string(),
                services::PROMPTS.name().to_string(),
                services::METRICS.name().to_string(),
                services::AGENTS.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let store = ctx.service_key(services::STORE)?;
        let memory = ctx.try_service_key(services::MEMORY);
        let runs = ctx.service_key(services::RUNS)?;
        let prompts = ctx.service_key(services::PROMPTS)?;
        let metrics = ctx.service_key(services::METRICS)?;
        let agents = ctx.service_key(services::AGENTS)?;
        let sessions = Arc::new(SessionRuntime::new(
            agents,
            SessionRuntimeDependencies {
                store,
                context: Some(ctx.service_key(services::CONTEXT)?),
                memory: memory.as_ref().map(|services| services.memory.clone()),
                run_engine: runs,
                prompts,
                metrics,
                memory_wakeup_tx: memory.as_ref().map(|services| services.wakeup_tx.clone()),
            },
            config.daemon.max_sessions,
        ));
        sessions
            .restore_default_session()
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        let dispose_sessions = sessions.clone();
        ctx.effect_fn(move || async move {
            dispose_sessions.abort_all().await;
        });
        ctx.provide_key(services::SESSIONS, sessions).await
    }
}
