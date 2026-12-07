use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::agent::factory::AgentFactory;
#[cfg(feature = "feature-web")]
use crate::agent::prompt::WEB_PROMPT_GUIDANCE;
use crate::agent::prompt::{format_standing_orders, system_prompt, PromptRegistration, PromptRuntime, PromptTarget};
#[cfg(feature = "feature-web")]
use crate::features::NETWORK_WEB;
#[cfg(feature = "feature-delegate")]
use crate::features::ORCHESTRATION_DELEGATE;
#[cfg(feature = "feature-work")]
use crate::features::ORCHESTRATION_WORK;
#[cfg(feature = "feature-workspace-read")]
use crate::features::WORKSPACE_READ;
#[cfg(feature = "feature-workspace-write")]
use crate::features::WORKSPACE_WRITE;
#[cfg(any(
    test,
    feature = "feature-web",
    feature = "feature-memory",
    feature = "feature-delegate",
    feature = "feature-work"
))]
use crate::features::FeatureId;
use crate::features::FeatureScopeId;
use crate::llm::providers::{LlmAdapterRegistration, LlmAdapterRegistry};
use crate::llm::registry::Registry as LlmRegistry;
use crate::llm::router::LlmRouter;
use crate::llm::types::{ProviderId, RouteConfig};
use crate::mcp::bridge::McpToolBridge;
use crate::mcp::client::{McpClientManager, McpServerConfig};
use crate::memory::paths::RuntimePaths;
#[cfg(feature = "feature-memory")]
use crate::memory::inference::LlmMemoryInference;
use crate::memory::system::{AssistantMemory, OperatorMemoryHandle, RuntimeMemoryHandle};
#[cfg(test)]
use crate::plugins::AgentPlugin;
use crate::runtime::chat_runtime::{SessionRuntime, SessionRuntimeDependencies};
use crate::runtime::config::AppConfig;
use crate::runtime::context::ContextCoordinator;
#[cfg(feature = "feature-workflow")]
use crate::runtime::graph::GraphRecoveryReport;
use crate::runtime::graph::{GraphEngine, ToolContract};
#[cfg(any(
    feature = "feature-delegate",
    feature = "feature-mcp",
    feature = "feature-workflow"
))]
use crate::runtime::graph::{GraphStore, LlmGraphPlanner, RuntimeGraphExecutor};
use crate::runtime::run::RunEngine;
use crate::runtime::store::RuntimeStore;
use crate::skills::SkillPackage;
use crate::tools::registry::{ToolRegistration, ToolRegistry};
use crate::workflow::WorkflowRunner;
#[cfg(feature = "feature-workflow")]
use crate::workflow::WorkflowRuntimeDependencies;

#[cfg(not(any(
    feature = "bundle-standard",
    feature = "bundle-minimal",
    feature = "bundle-research"
)))]
compile_error!("select exactly one MiuMiu bundle feature");

pub trait Bundle {
    fn name() -> &'static str;
    fn default_profile() -> crate::features::FeatureProfile;

    fn agent_loop() -> Arc<dyn miumiu_contracts::agent_loop::AgentLoop> {
        Arc::new(crate::llm::providers::agent_loop::BuiltinLoop)
    }

    fn compiled_features() -> &'static [&'static str];
    fn compiled_providers() -> &'static [ProviderId];
}

pub struct StandardBundle;
pub struct MinimalBundle;
pub struct ResearchBundle;

#[cfg(feature = "bundle-standard")]
impl Bundle for StandardBundle {
    fn name() -> &'static str {
        "standard"
    }

    fn default_profile() -> crate::features::FeatureProfile {
        crate::features::standard_profile()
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

pub(crate) struct MemoryRuntimeServices {
    pub memory: Arc<AssistantMemory>,
    pub runtime: RuntimeMemoryHandle,
    pub operator: OperatorMemoryHandle,
    pub wakeup_tx: tokio::sync::mpsc::Sender<()>,
}

pub(crate) struct GraphRuntimeServices {
    pub engine: Arc<GraphEngine>,
    #[cfg(feature = "feature-workflow")]
    pub recovery: GraphRecoveryReport,
}

#[cfg(test)]
pub(crate) struct ExtensionCatalog {
    pub packages: Vec<AgentPlugin>,
}

pub(crate) struct McpRuntimeServices {
    pub manager: Arc<McpClientManager>,
    pub plugin_servers: Arc<BTreeMap<String, McpServerConfig>>,
    pub bridge: Arc<McpToolBridge>,
}

pub(crate) struct WorkRuntimeServices {
    pub intake: Arc<crate::work::intake::WorkIntake>,
    pub runtime: Arc<crate::work::WorkRuntime>,
    pub driver: Arc<crate::work::driver::WorkDriver>,
}

/// Owned handles and tasks that must tear down in reverse startup order.
pub struct CompositionCleanup {
    adapter_registrations: Vec<LlmAdapterRegistration>,
    tool_registrations: Vec<ToolRegistration>,
    prompt_registrations: Vec<PromptRegistration>,
    working_context: Option<(
        Arc<ContextCoordinator>,
        Arc<crate::runtime::context::working_store::WorkingContext>,
    )>,
    #[cfg(feature = "feature-memory")]
    memory: Option<(Arc<AssistantMemory>, tokio::task::JoinHandle<()>)>,
    #[cfg(feature = "feature-mcp")]
    mcp: Option<(Arc<McpClientManager>, tokio::task::JoinHandle<()>)>,
    workflows: Option<Arc<WorkflowRunner>>,
    harness: Option<(
        Arc<crate::harness::AttemptCoordinator>,
        Vec<ToolRegistration>,
    )>,
    sessions: Option<Arc<SessionRuntime>>,
    work_driver: Option<Arc<crate::work::driver::WorkDriver>>,
}

impl CompositionCleanup {
    fn new() -> Self {
        Self {
            adapter_registrations: Vec::new(),
            tool_registrations: Vec::new(),
            prompt_registrations: Vec::new(),
            working_context: None,
            #[cfg(feature = "feature-memory")]
            memory: None,
            #[cfg(feature = "feature-mcp")]
            mcp: None,
            workflows: None,
            harness: None,
            sessions: None,
            work_driver: None,
        }
    }

    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        let mut errors = Vec::new();
        if let Some(driver) = self.work_driver.take() {
            if let Err(err) = driver.stop(Duration::from_secs(5)).await {
                errors.push(err.to_string());
            }
        }
        if let Some(sessions) = self.sessions.take() {
            sessions.abort_all().await;
        }
        if let Some((harness, registrations)) = self.harness.take() {
            harness.stop_tasks();
            drop(registrations);
            harness.join_tasks().await;
        }
        if let Some(workflows) = self.workflows.take() {
            workflows.wait_for_idle_drivers().await;
        }
        #[cfg(feature = "feature-mcp")]
        if let Some((manager, reconnect)) = self.mcp.take() {
            reconnect.abort();
            let _ = reconnect.await;
            if let Err(err) = manager.disconnect_all().await {
                errors.push(err.to_string());
            }
        }
        #[cfg(feature = "feature-memory")]
        if let Some((memory, worker)) = self.memory.take() {
            worker.abort();
            match worker.await {
                Ok(()) => {}
                Err(err) if err.is_cancelled() => {}
                Err(err) => errors.push(format!("memory worker failed: {err}")),
            }
            if let Err(err) = memory.drain(Duration::from_secs(10)).await {
                errors.push(err.to_string());
            }
        }
        self.tool_registrations.clear();
        self.prompt_registrations.clear();
        self.adapter_registrations.clear();
        if let Some((coordinator, wc)) = self.working_context.take() {
            if let Err(err) =
                crate::runtime::context::detach_working_context(coordinator, wc).await
            {
                errors.push(err.to_string());
            }
        }
        anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }
}

/// Constructed daemon services assembled in topological order.
pub struct CoreComposition {
    pub(crate) store: Arc<RuntimeStore>,
    pub(crate) context: Arc<ContextCoordinator>,
    pub(crate) llm_registry: Arc<LlmRegistry>,
    pub(crate) llm_router: Arc<LlmRouter>,
    pub(crate) sandbox: Arc<crate::tools::sandbox::Sandbox>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) metrics: Arc<crate::runtime::metrics::Metrics>,
    #[cfg(test)]
    pub(crate) runs: Arc<RunEngine>,
    pub(crate) subagents: Arc<crate::agent::subagent::SubAgentRegistry>,
    pub(crate) tasks: Arc<crate::runtime::task_broker::TaskBroker>,
    #[cfg(test)]
    pub(crate) extensions: Arc<ExtensionCatalog>,
    pub(crate) sessions: Arc<SessionRuntime>,
    pub(crate) memory: Option<Arc<MemoryRuntimeServices>>,
    pub(crate) graph: Option<Arc<GraphRuntimeServices>>,
    pub(crate) skills: Arc<Vec<SkillPackage>>,
    pub(crate) mcp: Option<Arc<McpRuntimeServices>>,
    pub(crate) workflows: Option<Arc<WorkflowRunner>>,
    pub(crate) work: Option<Arc<WorkRuntimeServices>>,
    pub(crate) cleanup: CompositionCleanup,
}

impl CoreComposition {
    pub(crate) async fn start<B: Bundle>(paths: &RuntimePaths) -> anyhow::Result<Self> {
        let config = match plugin_config::load_config_for_profile(paths, &B::default_profile())? {
            plugin_config::LoadConfigResult::Ok(config) => Arc::new(*config),
            plugin_config::LoadConfigResult::StubWritten { path } => {
                anyhow::bail!("config stub written at {path}; configure a provider and restart");
            }
        };
        validate_bundle_config::<B>(&config)?;

        let state = Arc::new(crate::runtime::store::open_state_store(&paths.runtime_store_dir)?);
        crate::work::validate_existing_storage(&state)?;
        let store = Arc::new(RuntimeStore::new(state));

        let mut cleanup = CompositionCleanup::new();
        let started = start_services::<B>(paths, config, store, &mut cleanup).await;
        match started {
            Ok(composition) => Ok(composition),
            Err(error) => match cleanup.shutdown().await {
                Ok(()) => Err(error),
                Err(cleanup_error) => {
                    Err(anyhow::anyhow!("{error}; startup rollback failed: {cleanup_error}"))
                }
            },
        }
    }

    #[cfg(test)]
    pub(crate) async fn shutdown(self) -> anyhow::Result<()> {
        self.cleanup.shutdown().await
    }
}

async fn start_services<B: Bundle>(
    paths: &RuntimePaths,
    config: Arc<AppConfig>,
    store: Arc<RuntimeStore>,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<CoreComposition> {
    let compiled = B::compiled_features();
    let database = Arc::new(crate::runtime::context::open_native(&paths.memory_store_dir)?);
    let context = ContextCoordinator::new(database, store.clone())?;
    context.recover_pending().await?;

    let trace: Arc<dyn miumiu_contracts::log::DispatchTrace> =
        Arc::new(miumiu_contracts::log::TracingSink);
    let wc = crate::runtime::context::attach_working_context(
        &context,
        config.shadow_planner_enabled,
        trace,
    )?;
    cleanup.working_context = Some((context.clone(), wc));

    let catalog = crate::llm::catalog::load_catalog(paths)?;
    let llm_registry = Arc::new(LlmRegistry::build(catalog, &config.llm)?);
    let llm_adapters = Arc::new(LlmAdapterRegistry::new());
    for spec in crate::llm::providers::PROVIDERS {
        if B::compiled_providers().contains(&spec.id) {
            cleanup
                .adapter_registrations
                .push(llm_adapters.register((spec.adapter)())?);
        }
    }
    for route in config.llm.routing.values() {
        validate_route_adapters(route, &llm_adapters)?;
    }
    let llm_router = Arc::new(LlmRouter::with_agent_loop(
        llm_registry.clone(),
        llm_adapters,
        B::agent_loop(),
    ));

    let sandbox_root = match config.workspace_root.as_deref() {
        Some(path) => PathBuf::from(path),
        None => std::env::current_dir()?,
    };
    let sandbox = crate::tools::sandbox::Sandbox::new(
        sandbox_root,
        crate::tools::sandbox::SandboxLimits::default(),
    )?;
    let tools = Arc::new(ToolRegistry::new());
    let metrics = Arc::new(crate::runtime::metrics::Metrics::new());

    #[cfg(feature = "feature-work")]
    crate::work::WorkContext::prepare_session_ownership(&store, &context.database, "local-user")?;
    let ledger = crate::harness::ledger::AttemptLedger::new(store.shared_state());
    let runs = Arc::new(RunEngine::new(store.clone()));
    ledger.recover()?;
    ledger.replay_projections(&store, &runs, &context).await?;
    let recovery = runs.recover_incomplete().await?;
    let native_recovery = context.recover_interrupted().await?;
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

    let subagents = Arc::new(crate::agent::subagent::SubAgentRegistry::new());
    let tasks = Arc::new(crate::runtime::task_broker::TaskBroker::new());
    let prompts = Arc::new(PromptRuntime::new());
    register_core_prompts(&prompts, &config, &sandbox, &store, cleanup)?;

    let default_features = Arc::new(config.agents.default_snapshot()?);
    let agents = Arc::new(AgentFactory::new(
        llm_router.clone(),
        tools.clone(),
        prompts.clone(),
        default_features.clone(),
        config.agents.run_budget.to_runtime(),
    ));

    let config_dir = Path::new(&paths.config)
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let extension_report = crate::plugins::load_plugin_paths(
        &config.plugins.paths,
        config_dir,
        Path::new(&paths.plugins_data_dir),
    );
    for diagnostic in &extension_report.diagnostics {
        tracing::warn!(
            plugin = diagnostic.plugin.as_deref().unwrap_or("unknown"),
            component = %diagnostic.component,
            path = %diagnostic.path,
            "extension package diagnostic: {}",
            diagnostic.error
        );
    }
    #[cfg(test)]
    let extensions = Arc::new(ExtensionCatalog {
        packages: extension_report.plugins,
    });
    #[cfg(feature = "feature-skills")]
    let extension_skills = extension_report.skills;
    #[cfg(feature = "feature-mcp")]
    let extension_mcp_servers = extension_report.mcp_servers;

    register_native_feature_tools(compiled, &sandbox, &tools, cleanup)?;

    #[cfg(feature = "feature-memory")]
    let memory = if compiled.contains(&crate::features::KNOWLEDGE_MEMORY) {
        Some(start_memory(paths, &config, &store, &llm_router, &context, &tools, cleanup).await?)
    } else {
        None
    };
    #[cfg(not(feature = "feature-memory"))]
    let memory: Option<Arc<MemoryRuntimeServices>> = None;
    #[cfg(not(feature = "feature-memory"))]
    let _ = &paths;

    #[cfg(any(
        feature = "feature-workflow",
        feature = "feature-delegate",
        feature = "feature-mcp"
    ))]
    let graph = if [
        crate::features::ORCHESTRATION_WORKFLOW,
        crate::features::ORCHESTRATION_DELEGATE,
        crate::features::EXTENSION_MCP,
    ]
    .iter()
    .any(|f| compiled.contains(f))
    {
        let runtime_memory = memory
            .as_ref()
            .expect("memory must be enabled whenever graph features are compiled")
            .runtime
            .clone();
        Some(
            start_graph(
                &store,
                &llm_router,
                &tools,
                &context,
                runtime_memory,
                &default_features,
            )
            .await?,
        )
    } else {
        None
    };
    #[cfg(not(any(
        feature = "feature-workflow",
        feature = "feature-delegate",
        feature = "feature-mcp"
    )))]
    let graph: Option<Arc<GraphRuntimeServices>> = None;

    #[cfg(feature = "feature-skills")]
    let skills = if compiled.contains(&crate::features::EXTENSION_SKILLS) {
        Arc::new(
            start_skills(
                paths,
                &config,
                &store,
                &tools,
                extension_skills,
                graph.as_deref(),
                &default_features,
                cleanup,
            )
            .await?,
        )
    } else {
        Arc::new(Vec::new())
    };
    #[cfg(not(feature = "feature-skills"))]
    let skills = Arc::new(Vec::new());

    #[cfg(feature = "feature-delegate")]
    if compiled.contains(&ORCHESTRATION_DELEGATE) {
        let graph_services = graph
            .as_deref()
            .expect("graph runtime must be started for delegate feature");
        let tool = crate::tools::implementations::delegate_tool::build_delegate_tool(
            graph_services.engine.clone(),
            subagents.clone(),
            crate::agent::prompt::configured_system_prompt(&config.standing_orders),
        );
        debug_assert_eq!(
            tool.feature,
            FeatureId::new(ORCHESTRATION_DELEGATE).expect("static feature id is valid")
        );
        cleanup
            .tool_registrations
            .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
        graph_services
            .engine
            .set_tool_snapshot(tools.generation(), tool_contracts(&tools, &default_features)?)
            .await;
    }

    #[cfg(feature = "feature-mcp")]
    let mcp = if compiled.contains(&crate::features::EXTENSION_MCP) {
        let graph_services = graph
            .as_deref()
            .expect("graph runtime must be started for MCP feature");
        Some(
            start_mcp(
                &config,
                &store,
                &tools,
                graph_services,
                &default_features,
                extension_mcp_servers,
                cleanup,
            )
            .await?,
        )
    } else {
        None
    };
    #[cfg(not(feature = "feature-mcp"))]
    let mcp: Option<Arc<McpRuntimeServices>> = None;

    #[cfg(feature = "feature-workflow")]
    let workflows = if compiled.contains(&crate::features::ORCHESTRATION_WORKFLOW) {
        let mem = memory
            .as_deref()
            .expect("memory must be enabled for workflow feature");
        let g = graph
            .as_deref()
            .expect("graph runtime must be started for workflow feature");
        let workflow_paths = if config.workflows.paths.is_empty() {
            vec![paths.workflows_dir.clone()]
        } else {
            config.workflows.paths.clone()
        };
        let runner = Arc::new(
            WorkflowRunner::load(
                &workflow_paths,
                WorkflowRuntimeDependencies {
                    store: store.clone(),
                    registry: tools.clone(),
                    router: llm_router.clone(),
                    graph_engine: g.engine.clone(),
                    memory: mem.runtime.clone(),
                    context: Some(context.clone()),
                    feature_scope: FeatureScopeId::GLOBAL,
                    feature_snapshot: default_features.clone(),
                },
            )
            .await?,
        );
        for diagnostic in runner.diagnostics() {
            tracing::warn!("workflow diagnostic: {diagnostic}");
        }
        cleanup.workflows = Some(runner.clone());
        Some(runner)
    } else {
        None
    };
    #[cfg(not(feature = "feature-workflow"))]
    let workflows: Option<Arc<WorkflowRunner>> = None;

    let budget = &config.agents.run_budget;
    let harness = crate::harness::AttemptCoordinator::new(
        store.clone(),
        PathBuf::from(&paths.state_dir),
        sandbox.root().into(),
        agents.default_features(),
        budget.max_total_tokens.is_some()
            || budget.max_model_iterations.is_some()
            || budget.max_duration_secs.is_some(),
        format_standing_orders(&config.standing_orders),
        &config.disabled_harnesses,
    );
    harness.configure(
        llm_router.clone(),
        tools.clone(),
        agents.default_features().as_ref().clone(),
        config.harness_advisor,
    );
    let proposal = tools.register_scoped(FeatureScopeId::GLOBAL, harness.proposal_tool())?;
    let evidence = tools.register_scoped(FeatureScopeId::GLOBAL, harness.evidence_tool())?;
    cleanup.harness = Some((harness.clone(), vec![proposal, evidence]));

    harness.restore(&context, &runs, None).await?;
    let sessions = Arc::new(SessionRuntime::new(
        agents,
        SessionRuntimeDependencies {
            harness: harness.clone(),
            store: store.clone(),
            context: Some(context.clone()),
            memory: memory.as_ref().map(|m| m.memory.clone()),
            run_engine: runs.clone(),
            prompts: prompts.clone(),
            metrics: metrics.clone(),
            memory_wakeup_tx: memory.as_ref().map(|m| m.wakeup_tx.clone()),
        },
        config.daemon.max_sessions,
    ));
    sessions.restore_default_session().await?;
    cleanup.sessions = Some(sessions.clone());

    #[cfg(feature = "feature-work")]
    let work = if compiled.contains(&ORCHESTRATION_WORK)
        && default_features.contains_feature_id(ORCHESTRATION_WORK)
    {
        Some(
            start_work(
                paths,
                &config,
                &store,
                &context,
                &runs,
                &sessions,
                &harness,
                &tools,
                &llm_router,
                &prompts,
                &sandbox,
                &default_features,
                compiled.contains(&crate::features::ORCHESTRATION_WORKFLOW),
                cleanup,
            )
            .await?,
        )
    } else {
        None
    };
    #[cfg(not(feature = "feature-work"))]
    let work: Option<Arc<WorkRuntimeServices>> = None;

    let mut owned_cleanup = CompositionCleanup::new();
    std::mem::swap(&mut owned_cleanup, cleanup);

    Ok(CoreComposition {
        store,
        context,
        llm_registry,
        llm_router,
        sandbox,
        tools,
        metrics,
        #[cfg(test)]
        runs,
        subagents,
        tasks,
        #[cfg(test)]
        extensions,
        sessions,
        memory,
        graph,
        skills,
        mcp,
        workflows,
        work,
        cleanup: owned_cleanup,
    })
}

fn register_core_prompts(
    prompts: &PromptRuntime,
    config: &AppConfig,
    sandbox: &crate::tools::sandbox::Sandbox,
    store: &Arc<RuntimeStore>,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<()> {
    cleanup.prompt_registrations.push(prompts.register(
        FeatureScopeId::GLOBAL,
        "core/persona",
        0,
        PromptTarget::System,
        None,
        |_| system_prompt(""),
    )?);
    #[cfg(feature = "feature-web")]
    cleanup.prompt_registrations.push(prompts.register(
        FeatureScopeId::GLOBAL,
        "feature/web-guidance",
        20,
        PromptTarget::System,
        Some(FeatureId::new(NETWORK_WEB).expect("static feature id is valid")),
        |_| WEB_PROMPT_GUIDANCE.to_string(),
    )?);
    #[cfg(feature = "feature-memory")]
    cleanup.prompt_registrations.push(prompts.register(
        FeatureScopeId::GLOBAL,
        "feature/context-guidance",
        25,
        PromptTarget::System,
        Some(FeatureId::new(crate::features::KNOWLEDGE_MEMORY).expect("static feature id")),
        |_| crate::agent::prompt::CONTEXT_PROMPT_GUIDANCE.to_string(),
    )?);
    let standing_orders = format_standing_orders(&config.standing_orders);
    cleanup.prompt_registrations.push(prompts.register(
        FeatureScopeId::GLOBAL,
        "core/standing-orders",
        10,
        PromptTarget::System,
        None,
        move |_| standing_orders.clone(),
    )?);
    cleanup.prompt_registrations.push(prompts.register(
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
    )?);
    let default_workspace = sandbox.root().to_string_lossy().to_string();
    let workspace_store = store.clone();
    cleanup.prompt_registrations.push(prompts.register(
        FeatureScopeId::GLOBAL,
        "context/workspace",
        10,
        PromptTarget::Ephemeral,
        None,
        move |request| {
            let effective = workspace_store
                .session_project_sync(&request.session_id)
                .ok()
                .flatten()
                .and_then(|project| project.workspace_root)
                .unwrap_or_else(|| default_workspace.clone());
            format!("Context:\n- Workspace: {effective}")
        },
    )?);
    let project_store = store.clone();
    cleanup.prompt_registrations.push(prompts.register(
        FeatureScopeId::GLOBAL,
        "context/project",
        15,
        PromptTarget::Ephemeral,
        None,
        move |request| {
            let Some(project) = project_store
                .session_project_sync(&request.session_id)
                .ok()
                .flatten()
            else {
                return String::new();
            };
            match project.instructions.as_deref().map(str::trim) {
                Some(instructions) if !instructions.is_empty() => format!(
                    "Project: {}\nInstructions:\n{instructions}",
                    project.name
                ),
                _ => String::new(),
            }
        },
    )?);
    Ok(())
}

fn register_native_feature_tools(
    compiled: &[&str],
    sandbox: &Arc<crate::tools::sandbox::Sandbox>,
    tools: &ToolRegistry,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<()> {
    #[cfg(feature = "feature-workspace-read")]
    if compiled.contains(&WORKSPACE_READ) {
        for tool in crate::tools::implementations::file_tools::file_tools(sandbox.clone()) {
            if tool.feature.as_str() == WORKSPACE_READ {
                cleanup
                    .tool_registrations
                    .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
            }
        }
    }
    #[cfg(feature = "feature-workspace-write")]
    if compiled.contains(&WORKSPACE_WRITE) {
        for tool in crate::tools::implementations::file_tools::file_tools(sandbox.clone()) {
            if tool.feature.as_str() == WORKSPACE_WRITE {
                cleanup
                    .tool_registrations
                    .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
            }
        }
    }
    #[cfg(feature = "feature-shell")]
    if compiled.contains(&crate::features::PROCESS_SHELL) {
        cleanup.tool_registrations.push(tools.register_scoped(
            FeatureScopeId::GLOBAL,
            crate::tools::implementations::shell_tools::shell_tool(sandbox.clone()),
        )?);
    }
    #[cfg(feature = "feature-web")]
    if compiled.contains(&NETWORK_WEB) {
        for tool in crate::tools::implementations::search_tools::search_tools() {
            cleanup
                .tool_registrations
                .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
        }
    }
    #[cfg(not(any(
        feature = "feature-workspace-read",
        feature = "feature-workspace-write",
        feature = "feature-shell",
        feature = "feature-web"
    )))]
    let _ = (compiled, sandbox, tools, cleanup);
    Ok(())
}

#[cfg(feature = "feature-memory")]
async fn start_memory(
    _paths: &RuntimePaths,
    config: &AppConfig,
    store: &Arc<RuntimeStore>,
    router: &Arc<LlmRouter>,
    coordinator: &Arc<ContextCoordinator>,
    tools: &ToolRegistry,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<Arc<MemoryRuntimeServices>> {
    cleanup
        .tool_registrations
        .push(tools.register_scoped(FeatureScopeId::GLOBAL, coordinator.tool())?);
    let inference = Arc::new(LlmMemoryInference::from_config(router.clone(), &config.llm)?);
    let bootstrap = AssistantMemory::bootstrap_with_inference(
        coordinator.database.clone(),
        store.clone(),
        inference,
    );
    let report = bootstrap.memory.drain(Duration::ZERO).await?;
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
    cleanup.memory = Some((bootstrap.memory.clone(), worker));
    Ok(Arc::new(MemoryRuntimeServices {
        memory: bootstrap.memory,
        runtime: bootstrap.runtime,
        operator: bootstrap.operator,
        wakeup_tx,
    }))
}

#[cfg(any(
    feature = "feature-delegate",
    feature = "feature-mcp",
    feature = "feature-workflow"
))]
async fn start_graph(
    store: &Arc<RuntimeStore>,
    router: &Arc<LlmRouter>,
    tools: &Arc<ToolRegistry>,
    coordinator: &Arc<ContextCoordinator>,
    runtime_memory: RuntimeMemoryHandle,
    features: &Arc<crate::features::FeatureSnapshot>,
) -> anyhow::Result<Arc<GraphRuntimeServices>> {
    let executor = Arc::new(
        RuntimeGraphExecutor::new(
            tools.clone(),
            router.clone(),
            runtime_memory,
            FeatureScopeId::GLOBAL,
            features.clone(),
        )
        .with_context(coordinator.clone()),
    );
    let engine = Arc::new(
        GraphEngine::new(GraphStore::new(store.clone()), executor)
            .with_feature_snapshot(features.clone())
            .with_context(coordinator.clone())
            .with_planner(Arc::new(
                LlmGraphPlanner::new(router.clone()).with_context(coordinator.clone()),
            )),
    );
    engine
        .set_tool_snapshot(tools.generation(), tool_contracts(tools, features)?)
        .await;
    let recovery = engine.recover_incomplete().await?;
    #[cfg(not(feature = "feature-workflow"))]
    let _ = recovery;
    Ok(Arc::new(GraphRuntimeServices {
        engine,
        #[cfg(feature = "feature-workflow")]
        recovery,
    }))
}

#[cfg(feature = "feature-skills")]
#[allow(clippy::too_many_arguments)]
async fn start_skills(
    paths: &RuntimePaths,
    config: &AppConfig,
    store: &RuntimeStore,
    tools: &ToolRegistry,
    extension_skills: Vec<SkillPackage>,
    graph: Option<&GraphRuntimeServices>,
    features: &crate::features::FeatureSnapshot,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<Vec<SkillPackage>> {
    let roots = if config.skills.roots.is_empty() {
        vec![paths.skills_dir.clone()]
    } else {
        config.skills.roots.clone()
    };
    let report = crate::skills::load_skill_roots(&roots);
    for diagnostic in &report.diagnostics {
        tracing::warn!(path = %diagnostic.path, "skill package diagnostic: {}", diagnostic.error);
    }
    let mut packages = report.packages;
    packages.extend(extension_skills);
    crate::skills::disambiguate_skill_invocations(&mut packages);
    cleanup
        .tool_registrations
        .extend(crate::skills::register_skill_tools(
            &packages,
            tools,
            FeatureScopeId::GLOBAL,
        )?);
    if let Some(graph) = graph {
        graph
            .engine
            .set_tool_snapshot(tools.generation(), tool_contracts(tools, features)?)
            .await;
    }
    store.upsert_skill_packages(&packages).await?;
    Ok(packages)
}

#[cfg(feature = "feature-mcp")]
async fn start_mcp(
    config: &AppConfig,
    store: &RuntimeStore,
    tools: &Arc<ToolRegistry>,
    graph: &GraphRuntimeServices,
    features: &Arc<crate::features::FeatureSnapshot>,
    extension_servers: BTreeMap<String, McpServerConfig>,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<Arc<McpRuntimeServices>> {
    let manager = Arc::new(McpClientManager::new());
    let mut servers = extension_servers.clone();
    for (name, server) in &config.mcp.servers {
        anyhow::ensure!(
            servers
                .insert(name.clone(), McpServerConfig::Stdio(server.clone()))
                .is_none(),
            "duplicate MCP server id `{name}`"
        );
    }
    let attempts = servers.iter().map(|(name, server)| {
        let manager = manager.clone();
        let name = name.clone();
        let server = server.clone();
        async move { (name.clone(), manager.connect(&name, &server).await) }
    });
    if let Ok(results) =
        tokio::time::timeout(Duration::from_secs(35), futures::future::join_all(attempts)).await
    {
        for (name, result) in results {
            if let Err(error) = result {
                tracing::warn!(server = %name, "MCP connection failed: {error}");
            }
        }
    }
    store
        .upsert_mcp_statuses(&manager.get_statuses().await)
        .await?;
    store.upsert_mcp_tools(&manager.list_tools().await).await?;
    let bridge = Arc::new(McpToolBridge::new(manager.clone(), FeatureScopeId::GLOBAL));
    bridge.reconcile(tools).await?;
    graph
        .engine
        .set_tool_snapshot(tools.generation(), tool_contracts(tools, features)?)
        .await;

    let reconnect_manager = manager.clone();
    let reconnect_bridge = bridge.clone();
    let reconnect_tools = tools.clone();
    let reconnect_graph = graph.engine.clone();
    let reconnect_features = features.clone();
    let reconnect = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            let reconnected = reconnect_manager.reconnect_failed().await;
            match reconnect_bridge.reconcile(&reconnect_tools).await {
                Ok(changes) if changes.changed() => {
                    if let Ok(contracts) = tool_contracts(&reconnect_tools, &reconnect_features) {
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
    cleanup.mcp = Some((manager.clone(), reconnect));
    Ok(Arc::new(McpRuntimeServices {
        manager,
        plugin_servers: Arc::new(extension_servers),
        bridge,
    }))
}

#[cfg(feature = "feature-work")]
#[allow(clippy::too_many_arguments)]
async fn start_work(
    paths: &RuntimePaths,
    config: &AppConfig,
    store: &Arc<RuntimeStore>,
    context: &Arc<ContextCoordinator>,
    runs: &Arc<RunEngine>,
    sessions: &Arc<SessionRuntime>,
    harness: &Arc<crate::harness::AttemptCoordinator>,
    tools: &Arc<ToolRegistry>,
    router: &Arc<LlmRouter>,
    prompts: &PromptRuntime,
    sandbox: &Arc<crate::tools::sandbox::Sandbox>,
    features: &Arc<crate::features::FeatureSnapshot>,
    graph_recovery: bool,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<Arc<WorkRuntimeServices>> {
    let engine = Arc::new(crate::work::WorkEngine::with_budget(
        store.clone(),
        context.database.clone(),
        "local-user",
        crate::work::WorkBudget {
            max_model_calls: config
                .agents
                .run_budget
                .max_model_iterations
                .map(|n| n.get() as u64),
            max_tokens: config.agents.run_budget.max_total_tokens.map(|n| n.get()),
            max_active_ms: config
                .agents
                .run_budget
                .max_duration_secs
                .map(|n| n.get().saturating_mul(1000)),
        },
    )?);
    let runtime = crate::work::WorkRuntime::with_environment_root(
        engine,
        sandbox.clone(),
        Path::new(&paths.data_dir).join("work-environments"),
        Some(features.as_ref().clone()),
    );
    let intake = crate::work::intake::WorkIntake::new(runtime.clone(), context.clone());
    runtime.install_graph_services(context.clone(), tools.clone(), router.clone());
    for tool in crate::work::front_tools::tools(intake.clone()) {
        cleanup
            .tool_registrations
            .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
    }
    cleanup.prompt_registrations.push(prompts.register(
        FeatureScopeId::GLOBAL,
        "feature/work-intake",
        30,
        PromptTarget::Ephemeral,
        Some(FeatureId::new(ORCHESTRATION_WORK).expect("static feature")),
        |_| crate::work::front_tools::GUIDANCE.into(),
    )?);
    harness.restore(context, runs.as_ref(), Some(&runtime)).await?;
    let driver = crate::work::driver::WorkDriver::start_with_limits(
        config.work.max_active_work,
        graph_recovery,
        runtime.clone(),
        runs.clone(),
        sessions.clone(),
        tools.clone(),
    )
    .await?;
    harness.work.get_or_init(|| Arc::downgrade(&driver));
    cleanup.work_driver = Some(driver.clone());
    Ok(Arc::new(WorkRuntimeServices {
        intake,
        runtime,
        driver,
    }))
}

pub(crate) fn tool_contracts(
    registry: &ToolRegistry,
    features: &crate::features::FeatureSnapshot,
) -> anyhow::Result<Vec<ToolContract>> {
    registry
        .snapshot(FeatureScopeId::GLOBAL, features)
        .list_tools()
        .into_iter()
        .map(|tool| {
            let schema_hash = crate::runtime::graph::runtime_executor::tool_contract_schema_hash(
                &tool.input_schema,
                &tool.output_schema,
                tool.effect,
            )?;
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
    use crate::tools::types::{Tool, ToolHandler, ToolInvocationContext};
    use miumiu_contracts::prompt::PromptRequest;
    use miumiu_contracts::tool::{MemoryExposureContract, ToolEffectContract};
    use serde_json::json;

    struct Echo;
    #[async_trait::async_trait]
    impl ToolHandler for Echo {
        async fn execute(
            &self,
            input: &serde_json::Value,
            _: &ToolInvocationContext,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(input.clone())
        }
    }

    #[tokio::test]
    async fn tool_and_prompt_follow_the_same_scope_without_leaking_into_sibling_scopes() {
        let tools = ToolRegistry::new();
        let prompts = PromptRuntime::new();
        let local = tools.allocate_scope();
        let sibling = tools.allocate_scope();
        let feature = FeatureId::new(crate::features::WORKSPACE_READ).unwrap();
        let tool_reg = tools
            .register_scoped(
                local,
                Tool {
                    name: "echo".into(),
                    description: "Echo text".into(),
                    input_schema: json!({"type":"object"}),
                    output_schema: json!({"type":"object"}),
                    feature: feature.clone(),
                    effect: ToolEffectContract::read_only(),
                    memory_exposure: MemoryExposureContract::none(),
                    handler: Arc::new(Echo),
                },
            )
            .unwrap();
        let prompt_reg = prompts
            .register(
                local,
                "echo-guidance",
                1,
                PromptTarget::System,
                Some(feature),
                |_| "Echo text".into(),
            )
            .unwrap();
        let features = crate::features::standard_snapshot();
        let request = PromptRequest {
            session_id: "scope-test".into(),
        };
        let frozen_tools = tools.snapshot(local, &features);
        let frozen_prompt = prompts.render(local, &features, &request);
        assert!(frozen_tools.get("echo").is_some());
        assert_eq!(frozen_prompt.system, "Echo text");
        assert!(tools.snapshot(sibling, &features).get("echo").is_none());
        assert!(prompts.render(sibling, &features, &request).system.is_empty());

        drop(tool_reg);
        drop(prompt_reg);
        assert!(tools.snapshot(local, &features).get("echo").is_none());
        assert!(prompts.render(local, &features, &request).system.is_empty());

        let wrong_scope = ToolInvocationContext::new(sibling, &features);
        let input = json!({"text": "original snapshot"});
        let denied = frozen_tools.execute("echo", &input, &wrong_scope).await.unwrap();
        assert_eq!(
            denied.outcome,
            miumiu_core::tool::ToolOutcome::RejectedBeforeDispatch
        );
        let original = ToolInvocationContext::new(local, &features);
        let allowed = frozen_tools.execute("echo", &input, &original).await.unwrap();
        assert_eq!(allowed.output, input);
    }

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
        let config = json!({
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
        let error = match CoreComposition::start::<DefaultBundle>(&paths).await {
            Err(error) => error,
            Ok(core) => {
                core.shutdown().await.unwrap();
                panic!("an unmounted feature instance must fail before publishing agents")
            }
        };
        assert!(error.to_string().contains("project-read"), "{error}");
        assert!(!Path::new(&paths.runtime_store_dir).exists());
        assert!(!Path::new(&paths.memory_store_dir).exists());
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
            let route = json!({"provider":"openrouter","model":"test/model"});
            std::fs::write(&paths.config, json!({
                "agents":crate::runtime::config::AgentProfilesConfig::from_profile(profile),
                "llm":{"providers":{"openrouter":{"apiKey":"test","baseUrl":"http://127.0.0.1:1"}},
                    "routing":{"chat":route,"general":route,"memory_dream":route,"memory_lawyer":route}}
            }).to_string()).unwrap();
            let state = RuntimeStore::open(&paths.runtime_store_dir).unwrap();
            let header = json!({"version":if future_inbox {1} else {u32::MAX},"owner":"local-user"});
            state
                .state()
                .put("runtime.work_v1", "meta/schema", header.clone())
                .unwrap();
            if future_inbox {
                state
                    .state()
                    .put(
                        "runtime.work_inbox_v1",
                        "meta",
                        json!({"version":2,"futureLayout":true}),
                    )
                    .unwrap();
            }
            drop(state);
            let error = match CoreComposition::start::<DefaultBundle>(&paths).await {
                Err(error) => error,
                Ok(core) => {
                    core.shutdown().await.unwrap();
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
                !Path::new(&paths.memory_store_dir).exists(),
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
            json!({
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

        let composition = CoreComposition::start::<DefaultBundle>(&paths).await.unwrap();
        assert_eq!(
            composition.work.is_some(),
            DefaultBundle::default_profile()
                .snapshot()
                .unwrap()
                .contains_feature_id(crate::features::ORCHESTRATION_WORK)
        );
        assert_eq!(
            composition.memory.is_some(),
            DefaultBundle::compiled_features().contains(&crate::features::KNOWLEDGE_MEMORY)
        );
        composition.shutdown().await.unwrap();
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
