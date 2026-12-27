use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::agent::factory::AgentFactory;
#[cfg(feature = "feature-web")]
use crate::agent::prompt::WEB_PROMPT_GUIDANCE;
use crate::agent::prompt::{format_standing_orders, system_prompt, PromptRuntime, PromptTarget};
#[cfg(feature = "feature-web")]
use crate::features::NETWORK_WEB;
#[cfg(feature = "feature-delegate")]
use crate::features::ORCHESTRATION_DELEGATE;
#[cfg(feature = "feature-work")]
use crate::features::ORCHESTRATION_WORK;
#[cfg(any(
    test,
    feature = "feature-web",
    feature = "feature-memory",
    feature = "feature-delegate",
    feature = "feature-work"
))]
use crate::features::FeatureId;
use crate::features::FeatureScopeId;
use crate::llm::registry::Registry as LlmRegistry;
use crate::llm::router::LlmRouter;
use crate::llm::types::{ProviderId, RouteConfig};
use crate::mcp::bridge::McpToolBridge;
use crate::mcp::client::{McpClientManager, McpServerConfig};
use crate::memory::paths::RuntimePaths;
use crate::runtime::chat_runtime::{SessionRuntime, SessionRuntimeDependencies};
use crate::runtime::config::AppConfig;
use crate::runtime::context::ContextCoordinator;
use crate::runtime::graph::GraphEngine;
#[cfg(feature = "feature-work-graph")]
use crate::runtime::graph::{GraphRecoveryReport, GraphStore, RuntimeGraphExecutor};
use crate::runtime::run::RunEngine;
use crate::runtime::store::RuntimeStore;
use crate::skills::SkillPackage;
use crate::tools::registry::{ToolRegistration, ToolRegistry};
use crate::tools::sandbox::{ProtectedPath, Protection};

#[cfg(not(any(
    feature = "bundle-standard",
    feature = "bundle-minimal",
    feature = "bundle-research"
)))]
compile_error!("select exactly one MiuMiu bundle feature");

pub trait Bundle {
    fn name() -> &'static str;
    fn default_profile() -> crate::features::FeatureProfile;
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
            crate::features::ORCHESTRATION_WORK_GRAPH,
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
        &[ProviderId::Anthropic, ProviderId::OpenAi]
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
        &[ProviderId::Anthropic, ProviderId::OpenAi]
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

pub(crate) struct GraphRuntimeServices {
    pub engine: Arc<GraphEngine>,
    #[cfg(feature = "feature-work-graph")]
    pub recovery: GraphRecoveryReport,
}

pub(crate) struct McpRuntimeServices {
    pub manager: Arc<McpClientManager>,
    pub bridge: Arc<McpToolBridge>,
}

#[cfg(feature = "feature-work")]
pub(crate) struct WorkRuntimeServices {
    pub intake: Arc<crate::work::intake::WorkIntake>,
    pub runtime: Arc<crate::work::WorkRuntime>,
    pub driver: Arc<crate::work::driver::WorkDriver>,
}

/// Owned handles and tasks that must tear down in reverse startup order.
pub struct CompositionCleanup {
    tool_registrations: Vec<ToolRegistration>,
    #[cfg(feature = "feature-mcp")]
    mcp: Option<(Arc<McpClientManager>, tokio::task::JoinHandle<()>)>,
    harness: Option<(
        Arc<crate::harness::AttemptCoordinator>,
        Vec<ToolRegistration>,
    )>,
    sessions: Option<Arc<SessionRuntime>>,
    #[cfg(feature = "feature-work")]
    work_driver: Option<Arc<crate::work::driver::WorkDriver>>,
    sweeper: Option<(tokio_util::sync::CancellationToken, tokio::task::JoinHandle<()>)>,
    projection_retry: Option<(tokio_util::sync::CancellationToken, tokio::task::JoinHandle<()>)>,
    #[cfg(feature = "feature-memory")]
    memory_upkeep: Option<(tokio_util::sync::CancellationToken, tokio::task::JoinHandle<()>)>,
}

impl CompositionCleanup {
    fn new() -> Self {
        Self {
            tool_registrations: Vec::new(),
            #[cfg(feature = "feature-mcp")]
            mcp: None,
            harness: None,
            sessions: None,
            #[cfg(feature = "feature-work")]
            work_driver: None,
            sweeper: None,
            projection_retry: None,
            #[cfg(feature = "feature-memory")]
            memory_upkeep: None,
        }
    }

    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        #[cfg_attr(
            not(any(feature = "feature-work", feature = "feature-mcp")),
            allow(unused_mut)
        )]
        let mut errors: Vec<String> = Vec::new();
        #[cfg(feature = "feature-memory")]
        if let Some((stop, upkeep)) = self.memory_upkeep.take() {
            stop.cancel();
            let _ = upkeep.await;
        }
        if let Some((stop, sweeper)) = self.sweeper.take() {
            stop.cancel();
            let _ = sweeper.await;
        }
        if let Some((stop, retry)) = self.projection_retry.take() {
            stop.cancel();
            let _ = retry.await;
        }
        #[cfg(feature = "feature-work")]
        if let Some(driver) = self.work_driver.take() {
            if let Err(err) = driver.stop(Duration::from_secs(5)).await {
                errors.push(err.to_string());
            }
        }
        if let Some(sessions) = self.sessions.take() {
            sessions.abort_all().await;
        }
        if let Some((_harness, registrations)) = self.harness.take() {
            drop(registrations);
        }
        #[cfg(feature = "feature-mcp")]
        if let Some((manager, reconnect)) = self.mcp.take() {
            reconnect.abort();
            let _ = reconnect.await;
            if let Err(err) = manager.disconnect_all().await {
                errors.push(err.to_string());
            }
        }
        self.tool_registrations.clear();
        anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }
}

/// Constructed daemon services assembled in topological order.
pub struct CoreComposition {
    pub(crate) store: Arc<RuntimeStore>,
    pub(crate) context: Arc<ContextCoordinator>,
    pub(crate) topics: Arc<crate::runtime::topic::TopicRegistry>,
    pub(crate) topic_router: Arc<crate::runtime::topic::TopicRouter>,
    pub(crate) llm_registry: Arc<LlmRegistry>,
    pub(crate) llm_router: Arc<LlmRouter>,
    pub(crate) sandbox: Arc<crate::tools::sandbox::Sandbox>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) metrics: Arc<crate::runtime::metrics::Metrics>,
    pub(crate) sessions: Arc<SessionRuntime>,
    pub(crate) desktop_layout: crate::runtime::desktop_layout::DesktopLayoutStore,
    pub(crate) session_sweeper: Arc<crate::runtime::session_purge::SessionSweeper>,
    pub(crate) control_events: crate::runtime::control_events::ControlEvents,
    pub(crate) graph: Option<Arc<GraphRuntimeServices>>,
    pub(crate) skills: Arc<Vec<SkillPackage>>,
    pub(crate) mcp: Option<Arc<McpRuntimeServices>>,
    #[cfg(feature = "feature-work")]
    pub(crate) work: Option<Arc<WorkRuntimeServices>>,
    /// The owner's `memory.distill.enabled`, where memory upkeep runs at all.
    pub(crate) distill_enabled: bool,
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
        for warning in &config.read_warnings {
            tracing::warn!("config.json: {warning}");
        }
        validate_bundle_config::<B>(&config)?;

        crate::runtime::state_reset::check_store_formats(paths)?;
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
    let database = Arc::new(crate::runtime::context::open_database(&paths.memory_store_dir)?);
    let context = ContextCoordinator::new(database, store.clone())?;
    context.set_shadow_planner(config.shadow_planner_enabled);
    let topics = crate::runtime::topic::TopicRegistry::new(store.shared_state());
    context.attach_topics(topics.clone());
    let control_events = crate::runtime::control_events::ControlEvents::new(store.clone());

    let desktop_layout = crate::runtime::desktop_layout::DesktopLayoutStore::new(
        store.shared_state(), control_events.clone(),
    );

    let catalog = crate::llm::catalog::load_catalog(paths)?;
    let llm_registry = Arc::new(LlmRegistry::build(catalog, &config.llm)?);
    let llm_providers = crate::llm::providers::PROVIDERS
        .iter()
        .filter(|spec| B::compiled_providers().contains(&spec.id))
        .map(crate::llm::providers::ProviderSpec::mount);
    let llm_router = Arc::new(LlmRouter::new(llm_registry.clone(), llm_providers));
    let topic_router = crate::runtime::topic::TopicRouter::new(
        topics.clone(),
        Some(crate::runtime::topic::LlmTopicClassifier::new(llm_router.clone())),
    );

    // Without a configured workspace the tools get a dedicated directory in the data
    // root, never the daemon's working directory (which may be `/` or the home).
    let sandbox_root = match config.workspace_root.as_deref() {
        Some(path) => PathBuf::from(path),
        None => {
            let dir = PathBuf::from(&paths.default_workspace);
            std::fs::create_dir_all(&dir)?;
            dir
        }
    };
    let sandbox = crate::tools::sandbox::Sandbox::protecting(
        sandbox_root,
        crate::tools::sandbox::SandboxLimits::default(),
        &protected_paths(paths, dirs::home_dir().as_deref()),
        &exempt_paths(paths),
        process_policy(&config).await,
    )?;
    let tools = Arc::new(ToolRegistry::new());
    let metrics = Arc::new(crate::runtime::metrics::Metrics::new());

    // This is the only attempt ledger: every module that reads or writes
    // attempts receives it from here. Work's round guards go in with it
    // whenever Work is compiled: recovery closes Work-bound attempts before
    // (and whether or not) the Work runtime starts.
    #[cfg(feature = "feature-work")]
    let round_guards: Option<Arc<dyn crate::harness::round::RoundGuards>> = Some(Arc::new(crate::work::WorkGuards));
    #[cfg(not(feature = "feature-work"))]
    let round_guards = None;
    let ledger = crate::harness::ledger::AttemptLedger::new(store.shared_state(), round_guards);
    let runs = Arc::new(RunEngine::new(store.clone()));
    // A purge the last process confirmed but did not finish first loses the
    // session's copies, so nothing below replays into the purged session.
    let session_sweeper = crate::runtime::session_purge::SessionSweeper::new(
        context.clone(),
        crate::runtime::session_purge::SessionCopies::new(store.clone(), ledger.clone(), topics.clone()),
    );
    session_sweeper.forget_copies_of_pending_purges().await?;
    let stop_sweeping = tokio_util::sync::CancellationToken::new();
    cleanup.sweeper = Some((stop_sweeping.clone(), session_sweeper.clone().spawn(stop_sweeping)));
    recover_executions(&ledger, &runs, &context).await?;

    let prompts = Arc::new(PromptRuntime::new());
    register_core_prompts(&prompts, &config, &sandbox, &store, &topics)?;

    let default_features = Arc::new(config.agents.default_snapshot()?);
    let agents = Arc::new(AgentFactory::new(
        llm_router.clone(),
        tools.clone(),
        prompts.clone(),
        default_features.clone(),
        config.agents.run_budget.to_runtime(),
        sandbox.clone(),
    ));

    register_native_feature_tools(compiled, &sandbox, &context, &tools, cleanup)?;

    // Agent calls, the delegate tool's and a graph's agent nodes', reach the
    // session runtime once it is built below.
    let agent_calls = crate::runtime::agent_call::AgentCalls::default();
    #[cfg(feature = "feature-work-graph")]
    let graph = if compiled.contains(&crate::features::ORCHESTRATION_WORK_GRAPH) {
        Some(
            start_graph(
                &store,
                &llm_router,
                &tools,
                &context,
                &default_features,
                // A non-Work graph's agent nodes are sub-agents as the
                // delegate tool's are, under the same instructions.
                crate::tools::implementations::delegate_tool::sub_agent_instructions(
                    &crate::agent::prompt::configured_system_prompt(&config.standing_orders),
                ),
                agent_calls.clone(),
                &crate::runtime::agent_call::CallRecords { ledger: &ledger, runs: &runs },
            )
            .await?,
        )
    } else {
        None
    };
    #[cfg(not(feature = "feature-work-graph"))]
    let graph: Option<Arc<GraphRuntimeServices>> = None;

    #[cfg(feature = "feature-skills")]
    let skills = if compiled.contains(&crate::features::EXTENSION_SKILLS) {
        Arc::new(
            start_skills(paths, &config, &tools, &prompts, &sandbox, cleanup).await?,
        )
    } else {
        Arc::new(Vec::new())
    };
    #[cfg(not(feature = "feature-skills"))]
    let skills = Arc::new(Vec::new());

    #[cfg(feature = "feature-delegate")]
    if compiled.contains(&ORCHESTRATION_DELEGATE) {
        let tool = crate::tools::implementations::delegate_tool::build_delegate_tool(
            agent_calls.clone(),
            crate::tools::implementations::delegate_tool::sub_agent_instructions(
                &crate::agent::prompt::configured_system_prompt(&config.standing_orders),
            ),
        );
        debug_assert_eq!(
            tool.feature,
            FeatureId::new(ORCHESTRATION_DELEGATE).expect("static feature id is valid")
        );
        cleanup
            .tool_registrations
            .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
    }

    #[cfg(feature = "feature-mcp")]
    let mcp = if compiled.contains(&crate::features::EXTENSION_MCP) {
        Some(start_mcp(&config, &tools, cleanup).await?)
    } else {
        None
    };
    #[cfg(not(feature = "feature-mcp"))]
    let mcp: Option<Arc<McpRuntimeServices>> = None;


    let budget = &config.agents.run_budget;
    let env = crate::harness::drivers::Env { vars: std::env::vars_os().collect(), home: dirs::home_dir() };
    let external = config.harnesses.iter().map(|(id, entry)| crate::harness::drivers::driver_for(id, entry, &env, &sandbox));
    let drivers = crate::harness::Drivers::new(
        Arc::new(crate::harness::BuiltinDriver::new(
            ledger.clone(),
            llm_router.clone(),
            agents.default_features(),
        )),
        external,
    )?;
    let harness = crate::harness::AttemptCoordinator::new(
        store.clone(),
        ledger.clone(),
        drivers,
        sandbox.root().into(),
        agents.default_features(),
        budget.max_total_tokens.is_some() || budget.max_model_iterations.is_some(),
        config.max_runtime_mode,
        format_standing_orders(&config.standing_orders),
    );
    harness.configure(
        llm_router.clone(),
        tools.clone(),
        agents.default_features().as_ref().clone(),
        config.harness_advisor,
    );
    // Saving a custom profile refuses a driver's id, but one saved before an
    // ACP agent took that id would be routed as the agent.
    if let Some(taken) = harness.profiles()?.into_iter().find(|profile| config.harnesses.contains_key(&profile.id)) {
        anyhow::bail!("harnesses.{0} takes the id of the saved harness profile {0}; give the agent another id", taken.id);
    }
    let evidence = tools.register_scoped(FeatureScopeId::GLOBAL, harness.evidence_tool())?;
    cleanup.harness = Some((harness.clone(), vec![evidence]));

    harness.restore(&context, None).await?;
    // From here on, the projections this process could not make are retried.
    let stop_projecting = tokio_util::sync::CancellationToken::new();
    cleanup.projection_retry = Some((stop_projecting.clone(), harness.spawn_projection_retry(stop_projecting)));
    let sessions = SessionRuntime::new(
        agents,
        SessionRuntimeDependencies {
            harness: harness.clone(),
            store: store.clone(),
            context: context.clone(),
            topics: topics.clone(),
            topic_router: topic_router.clone(),
            run_engine: runs.clone(),
            prompts: prompts.clone(),
            metrics: metrics.clone(),
        },
        config.daemon.max_sessions,
    );
    agent_calls.bind(&sessions);
    sessions.default_session().await?;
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
                compiled.contains(&crate::features::ORCHESTRATION_WORK_GRAPH),
                cleanup,
            )
            .await?,
        )
    } else {
        None
    };

    #[cfg(feature = "feature-memory")]
    let memory_upkeep = compiled.contains(&crate::features::KNOWLEDGE_MEMORY)
        && default_features.contains_feature_id(crate::features::KNOWLEDGE_MEMORY);
    #[cfg(not(feature = "feature-memory"))]
    let memory_upkeep = false;
    let distill_enabled = memory_upkeep && config.memory.distill.enabled;
    #[cfg(feature = "feature-memory")]
    if memory_upkeep {
        let guard = crate::runtime::session_purge::SessionEndGuard::new(
            context.clone(),
            store.clone(),
            #[cfg(feature = "feature-work")]
            work.as_ref().map(|services| services.runtime.clone()),
        );
        let expirer = crate::runtime::session_purge::SessionExpirer::new(
            guard,
            sessions.clone(),
            session_sweeper.clone(),
            control_events.clone(),
        );
        start_memory_upkeep(&config, &store, &context, &llm_router, &tools, expirer, cleanup);
    }

    let mut owned_cleanup = CompositionCleanup::new();
    std::mem::swap(&mut owned_cleanup, cleanup);

    Ok(CoreComposition {
        store,
        context,
        topics,
        topic_router,
        llm_registry,
        llm_router,
        sandbox,
        tools,
        metrics,
        sessions,
        session_sweeper,
        desktop_layout,
        control_events,
        graph,
        skills,
        mcp,
        #[cfg(feature = "feature-work")]
        work,
        distill_enabled,
        cleanup: owned_cleanup,
    })
}

/// Startup recovery of the executions the previous process left, before the
/// harness is built, in order: the ledger decides what it can about the
/// attempts left open (recover), the attempts left in doubt only by agent
/// calls that ended or never ran are reconciled from those calls (the
/// second pass), decided outcomes are projected into history and run
/// records (replay), the run records still running become interrupted, and
/// then the open-turn walk ends every turn without a live owner. The
/// harness's `restore`, graph recovery (start_graph) and Work recovery run
/// later and read the turns this leaves.
pub(crate) async fn recover_executions(
    ledger: &crate::harness::ledger::AttemptLedger,
    runs: &RunEngine,
    context: &ContextCoordinator,
) -> anyhow::Result<()> {
    ledger.recover()?;
    let reconciled = crate::runtime::agent_call::reconcile_parents_of_ended_calls(ledger, runs, context).await?;
    ledger.replay_projections(runs, context).await?;
    let recovery = runs.recover_incomplete().await?;
    let native_recovery = context.recover_interrupted(ledger).await?;
    if recovery.runs > 0 || recovery.steps > 0 || native_recovery > 0 || reconciled > 0 {
        tracing::warn!(
            runs = recovery.runs,
            steps = recovery.steps,
            native_operations = native_recovery,
            reconciled_from_calls = reconciled,
            "recovered incomplete executions"
        );
    }
    Ok(())
}

fn register_core_prompts(
    prompts: &PromptRuntime,
    config: &AppConfig,
    sandbox: &crate::tools::sandbox::Sandbox,
    store: &Arc<RuntimeStore>,
    topics: &Arc<crate::runtime::topic::TopicRegistry>,
) -> anyhow::Result<()> {
    prompts.add("core/persona", 0, PromptTarget::System, None, |_| {
        system_prompt("")
    })?;
    #[cfg(feature = "feature-web")]
    prompts.add(
        "feature/web-guidance",
        20,
        PromptTarget::System,
        Some(FeatureId::new(NETWORK_WEB).expect("static feature id is valid")),
        |_| WEB_PROMPT_GUIDANCE.to_string(),
    )?;
    #[cfg(feature = "feature-memory")]
    prompts.add(
        "feature/context-guidance",
        25,
        PromptTarget::System,
        Some(FeatureId::new(crate::features::KNOWLEDGE_MEMORY).expect("static feature id")),
        |_| crate::agent::prompt::CONTEXT_PROMPT_GUIDANCE.to_string(),
    )?;
    let standing_orders = format_standing_orders(&config.standing_orders);
    prompts.add(
        "core/standing-orders",
        10,
        PromptTarget::System,
        None,
        move |_| standing_orders.clone(),
    )?;
    let default_workspace = sandbox.root().to_string_lossy().to_string();
    let workspace_store = store.clone();
    let workspace_topics = topics.clone();
    prompts.add(
        "context/workspace",
        10,
        PromptTarget::Ephemeral,
        None,
        move |request| {
            let effective = crate::runtime::topic::resolve_effective_workspace_and_project(
                &workspace_topics,
                &workspace_store,
                &request.session_id,
                request.topic_id,
            )
            .ok()
            .and_then(|(ws, _)| ws)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| default_workspace.clone());
            format!("Context:\n- Workspace: {effective}")
        },
    )?;
    let project_store = store.clone();
    let project_topics = topics.clone();
    prompts.add(
        "context/project",
        15,
        PromptTarget::Ephemeral,
        None,
        move |request| {
            let Some(project) = crate::runtime::topic::resolve_effective_workspace_and_project(
                &project_topics,
                &project_store,
                &request.session_id,
                request.topic_id,
            )
            .ok()
            .and_then(|(_, project)| project)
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
    )?;
    prompts.add("context/time", 20, PromptTarget::Ephemeral, None, |_| {
        format!(
            "Context:\n- Current time: {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M %Z")
        )
    })?;
    Ok(())
}

fn register_native_feature_tools(
    compiled: &[&str],
    sandbox: &Arc<crate::tools::sandbox::Sandbox>,
    context: &Arc<ContextCoordinator>,
    tools: &ToolRegistry,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<()> {
    #[cfg(feature = "feature-memory")]
    if compiled.contains(&crate::features::KNOWLEDGE_MEMORY) {
        cleanup
            .tool_registrations
            .push(tools.register_scoped(FeatureScopeId::GLOBAL, context.tool())?);
    }
    #[cfg(any(feature = "feature-workspace-read", feature = "feature-workspace-write"))]
    for tool in crate::tools::implementations::file_tools::file_tools(sandbox.clone()) {
        if compiled.contains(&tool.feature.as_str()) {
            cleanup
                .tool_registrations
                .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
        }
    }
    // Without process confinement there is no shell to offer: it never runs
    // unconfined.
    #[cfg(feature = "feature-shell")]
    if compiled.contains(&crate::features::PROCESS_SHELL) && sandbox.confines_processes() {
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
    #[cfg(not(feature = "feature-memory"))]
    let _ = context;
    #[cfg(not(any(
        feature = "feature-memory",
        feature = "feature-workspace-read",
        feature = "feature-workspace-write",
        feature = "feature-shell",
        feature = "feature-web"
    )))]
    let _ = (compiled, tools, cleanup);
    #[cfg(not(any(
        feature = "feature-workspace-read",
        feature = "feature-workspace-write",
        feature = "feature-shell",
    )))]
    let _ = sandbox;
    Ok(())
}

/// The one background task that distills chat sessions into memories and
/// expires idle ones. It runs with distillation off too, to expire them.
#[cfg(feature = "feature-memory")]
fn start_memory_upkeep(
    config: &AppConfig,
    store: &Arc<RuntimeStore>,
    context: &Arc<ContextCoordinator>,
    router: &Arc<LlmRouter>,
    tools: &Arc<ToolRegistry>,
    expirer: crate::runtime::session_purge::SessionExpirer,
    cleanup: &mut CompositionCleanup,
) {
    let upkeep = crate::memory::upkeep::MemoryUpkeep::new(
        context.clone(),
        store.clone(),
        Arc::new(crate::memory::distill::LlmDistiller::new(router.clone())),
        tools.clone(),
        config.memory.clone(),
        expirer,
    );
    let stop = tokio_util::sync::CancellationToken::new();
    cleanup.memory_upkeep = Some((stop.clone(), upkeep.spawn(stop)));
}

/// Probes `sandbox-exec` once. When it does not work nothing that runs confined
/// runs at all: no shell is registered, and skill scripts, coding Work shells and
/// ACP agents refuse with "process confinement unavailable". Codex does not run
/// confined (its own sandbox is its own concern).
async fn process_policy(config: &AppConfig) -> crate::tools::confinement::ProcessPolicy {
    use crate::tools::confinement::{shell_environment, ProcessPolicy, SANDBOX_EXEC};
    let environment = shell_environment(std::env::vars_os(), &config.shell_env);
    let policy = ProcessPolicy::probe(PathBuf::from(SANDBOX_EXEC), environment).await;
    if !policy.confines() {
        tracing::warn!(
            launcher = SANDBOX_EXEC,
            "process confinement unavailable: no shell is offered, and skill scripts, coding Works and ACP agents refuse to run"
        );
    }
    policy
}

/// Paths no file tool may read or write, wherever the workspace is: the daemon's
/// whole data root and common credential stores in the owner's `home`. A shell is
/// kept out of them too, except that it may read `~/.ssh` (SSH Git); an ACP agent
/// only out of the daemon's own, and Codex's process out of none. The data root is
/// protected as a whole, not by its known entries, so what nobody listed is denied
/// too: the config staged with its API keys before its rename, backups older
/// versions left, the desktop's log and data.
fn protected_paths(paths: &RuntimePaths, home: Option<&Path>) -> Vec<ProtectedPath> {
    let mut protected = vec![ProtectedPath::new(&paths.root, Protection::DaemonOwned)];
    if let Some(home) = home {
        let credentials = [".codex", ".aws", ".gnupg", ".config/gcloud", ".gemini", ".claude", ".claude.json", ".netrc"];
        protected.extend(credentials.map(|name| ProtectedPath::new(home.join(name), Protection::Credential)));
        protected.push(ProtectedPath::new(home.join(".ssh"), Protection::ShellReadable));
    }
    protected
}

/// The one directory of the data root that is not the daemon's: the default
/// workspace, which the tools work in when the config names none.
fn exempt_paths(paths: &RuntimePaths) -> Vec<PathBuf> {
    vec![PathBuf::from(&paths.default_workspace)]
}

#[cfg(feature = "feature-work-graph")]
async fn start_graph(
    store: &Arc<RuntimeStore>,
    router: &Arc<LlmRouter>,
    tools: &Arc<ToolRegistry>,
    coordinator: &Arc<ContextCoordinator>,
    features: &Arc<crate::features::FeatureSnapshot>,
    agent_instructions: String,
    agent_calls: crate::runtime::agent_call::AgentCalls,
    calls: &crate::runtime::agent_call::CallRecords<'_>,
) -> anyhow::Result<Arc<GraphRuntimeServices>> {
    let executor = Arc::new(
        RuntimeGraphExecutor::new(
            tools.clone(),
            router.clone(),
            FeatureScopeId::GLOBAL,
            features.clone(),
            agent_instructions,
            agent_calls,
        )
        .with_context(coordinator.clone()),
    );
    let engine = Arc::new(
        GraphEngine::new(GraphStore::new(store.clone()), executor)
            .with_feature_snapshot(features.clone())
            .with_context(coordinator.clone()),
    );
    // Its runs' agent calls were recovered with the attempts before it.
    let recovery = engine.recover_incomplete(calls).await?;
    Ok(Arc::new(GraphRuntimeServices { engine, recovery }))
}

#[cfg(feature = "feature-skills")]
async fn start_skills(
    paths: &RuntimePaths,
    config: &AppConfig,
    tools: &ToolRegistry,
    prompts: &PromptRuntime,
    sandbox: &Arc<crate::tools::sandbox::Sandbox>,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<Vec<SkillPackage>> {
    let roots = if config.skills.roots.is_empty() {
        vec![paths.skills_dir.clone()]
    } else {
        config.skills.roots.clone()
    };
    let (report, instructions) = crate::skills::load_with_instructions(&roots);
    for diagnostic in &report.diagnostics {
        tracing::warn!(path = %diagnostic.path, "skill package diagnostic: {}", diagnostic.error);
    }
    let packages = report.packages;
    if packages.is_empty() {
        return Ok(packages);
    }
    let reader = instructions.tool();
    let guidance = crate::skills::guidance(&packages);
    prompts.add(
        "feature/skills",
        25,
        PromptTarget::System,
        Some(reader.feature.clone()),
        move |_| guidance.clone(),
    )?;
    cleanup.tool_registrations.push(tools.register_scoped(FeatureScopeId::GLOBAL, reader)?);
    cleanup
        .tool_registrations
        .extend(crate::skills::register_skill_tools(
            &packages,
            tools,
            FeatureScopeId::GLOBAL,
            sandbox,
        )?);
    Ok(packages)
}

#[cfg(feature = "feature-mcp")]
async fn start_mcp(
    config: &AppConfig,
    tools: &Arc<ToolRegistry>,
    cleanup: &mut CompositionCleanup,
) -> anyhow::Result<Arc<McpRuntimeServices>> {
    let manager = Arc::new(McpClientManager::new());
    let connected = connect_mcp_batch(&manager, &config.mcp.servers).await;
    drop(connected);
    let bridge = Arc::new(McpToolBridge::new(manager.clone(), FeatureScopeId::GLOBAL));
    bridge.reconcile(tools).await?;

    let reconnect_manager = manager.clone();
    let reconnect_bridge = bridge.clone();
    let reconnect_tools = tools.clone();
    let reconnect = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            let reconnected = reconnect_manager.reconnect_failed().await;
            if let Err(error) = reconnect_bridge.reconcile(&reconnect_tools).await {
                tracing::warn!("failed to reconcile MCP tools: {error}");
            }
            if !reconnected.is_empty() {
                tracing::info!(servers = reconnected.len(), "MCP servers reconnected");
            }
        }
    });
    cleanup.mcp = Some((manager.clone(), reconnect));
    Ok(Arc::new(McpRuntimeServices { manager, bridge }))
}

pub(crate) async fn connect_mcp_batch(
    manager: &Arc<McpClientManager>,
    servers: &BTreeMap<String, McpServerConfig>,
) -> Vec<String> {
    let attempts = servers.iter().map(|(name, server)| {
        let manager = manager.clone();
        let name = name.clone();
        let server = server.clone();
        async move { (name.clone(), manager.connect(&name, &server).await) }
    });
    let mut connected = Vec::new();
    match tokio::time::timeout(Duration::from_secs(35), futures::future::join_all(attempts)).await {
        Ok(results) => {
            for (name, result) in results {
                match result {
                    Ok(()) => connected.push(name),
                    Err(error) => tracing::warn!(server = %name, "MCP connection failed: {error}"),
                }
            }
        }
        Err(_) => tracing::warn!("MCP connection budget exhausted; pending servers will reconnect in the background"),
    }
    connected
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
    let runtime = crate::work::WorkRuntime::with_options(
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
        sandbox.clone(),
        PathBuf::from(&paths.data_dir).join("work-environments"),
        Some(features.as_ref().clone()),
    )?;
    let intake = crate::work::intake::WorkIntake::new(runtime.clone(), context.clone());
    sessions.attach_work_intake(intake.clone());
    // A delegated step's agent call reaches the session runtime, built by now.
    let calls = crate::runtime::agent_call::AgentCalls::default();
    calls.bind(sessions);
    runtime.install_graph_services(router.clone(), calls);
    for tool in crate::work::front_tools::tools(intake.clone()) {
        cleanup
            .tool_registrations
            .push(tools.register_scoped(FeatureScopeId::GLOBAL, tool)?);
    }
    prompts.add(
        "feature/work-intake",
        30,
        PromptTarget::Ephemeral,
        Some(FeatureId::new(ORCHESTRATION_WORK).expect("static feature")),
        |_| crate::work::front_tools::GUIDANCE.into(),
    )?;
    harness.restore(context, Some(runtime.clone())).await?;
    let driver = crate::work::driver::WorkDriver::start_with_limits(
        config.work.max_active_work,
        graph_recovery,
        runtime.clone(),
        runs.clone(),
        sessions.clone(),
        tools.clone(),
        harness.clone(),
    )
    .await?;
    driver.attach_intake(intake.clone()).await;
    cleanup.work_driver = Some(driver.clone());
    Ok(Arc::new(WorkRuntimeServices {
        intake,
        runtime,
        driver,
    }))
}

pub(crate) fn validate_bundle_config<B: Bundle>(config: &AppConfig) -> anyhow::Result<()> {
    let compiled_features = B::compiled_features();
    for profile in config.agents.profiles.values() {
        let snapshot = profile.snapshot()?;
        for feature in snapshot.grants.keys() {
            anyhow::ensure!(
                compiled_features.contains(&feature.as_str()),
                "feature `{feature}` is selected by profile `{}` but not compiled into bundle `{}`",
                snapshot.profile_id,
                B::name()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use crate::tools::types::{Tool, ToolHandler, ToolInvocationContext};
    use miumiu_contracts::prompt::PromptRequest;
    use miumiu_contracts::tool::ToolEffectContract;
    use serde_json::json;

    #[tokio::test]
    async fn minute_clock_follows_workspace_and_project() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
        let db = Arc::new(crate::runtime::context::open_database(tmp.path().join("context")).unwrap());
        let _context = ContextCoordinator::new(db, store.clone()).unwrap();
        let project = store.create_project("Demo", None, Some("Keep it local".into())).await.unwrap();
        store.create_session_metadata("clock", "chat", None, Some(project.id)).await.unwrap();
        let topics = crate::runtime::topic::TopicRegistry::new(store.shared_state());
        let sandbox = crate::tools::sandbox::Sandbox::new(tmp.path().into(), Default::default()).unwrap();
        let profile = DefaultBundle::default_profile();
        let config = serde_json::from_value(plugin_config::stub_config_json(&profile)).unwrap();
        let prompts = PromptRuntime::new();
        register_core_prompts(&prompts, &config, &sandbox, &store, &topics).unwrap();
        let request = PromptRequest { session_id: "clock".into(), topic_id: None };
        let context = prompts.render(&profile.snapshot().unwrap(), &request).ephemeral;
        assert!(context[0].contains("Workspace:"));
        assert!(context[1].contains("Keep it local"));
        let time = context[2].strip_prefix("Context:\n- Current time: ").unwrap();
        let (minute, _) = time.rsplit_once(' ').unwrap();
        chrono::NaiveDateTime::parse_from_str(minute, "%Y-%m-%d %H:%M").unwrap();
    }

    #[cfg(feature = "feature-skills")]
    #[tokio::test]
    async fn skills_disclose_metadata_and_read_only_loaded_instructions() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(&paths.config, r#"{"llm":{"providers":{},"routing":{}}}"#).unwrap();
        let plugin_config::LoadConfigResult::Ok(config) = plugin_config::load_config(&paths).unwrap()
        else { panic!("expected a loaded config") };
        let sandbox = crate::tools::sandbox::Sandbox::new(tmp.path().into(), Default::default()).unwrap();
        let tools = ToolRegistry::new();
        let prompts = PromptRuntime::new();
        let mut cleanup = CompositionCleanup::new();
        let features = crate::features::standard_snapshot();
        let scope = FeatureScopeId::GLOBAL;
        let request = PromptRequest { session_id: "skills".into(), topic_id: None };
        start_skills(&paths, &config, &tools, &prompts, &sandbox, &mut cleanup).await.unwrap();
        assert!(prompts.render(&features, &request).system.is_empty());
        assert!(tools.snapshot(scope, &features).get("skill_read").is_none());

        let root = Path::new(&paths.skills_dir);
        for (id, description) in [("Demo", "Demo skill".into()), ("Other", "文".repeat(5000))] {
            std::fs::create_dir(root.join(id)).unwrap();
            std::fs::write(
                root.join(id).join("SKILL.md"),
                format!("---\r\nname: {id}\r\ndescription: {description}\r\n---\r\nprivate instructions"),
            ).unwrap();
        }
        start_skills(&paths, &config, &tools, &prompts, &sandbox, &mut cleanup).await.unwrap();
        let system = prompts.render(&features, &request).system;
        assert!(system.len() <= 4096 && system.contains("skill_read(name)"));
        assert!(system.contains("Demo: Demo skill") && system.contains("Other: 文"));
        assert!(!system.contains("private instructions"));

        std::fs::write(root.join("Demo/SKILL.md"), "replacement").unwrap();
        let snapshot = tools.snapshot(scope, &features);
        let context = ToolInvocationContext::new(scope, &features);
        assert_eq!(snapshot.get("skill_read").unwrap().effect, ToolEffectContract::read_only());
        let result = snapshot.execute("skill_read", &json!({"name":"Demo"}), &context).await;
        assert_eq!(result.output, json!({"body":"private instructions"}));
        for name in ["missing", "../Demo", "Demo/SKILL.md"] {
            assert!(!snapshot.execute("skill_read", &json!({"name":name}), &context).await.success);
        }
    }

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
                    distillable: false,
                    handler: Arc::new(Echo),
                },
            )
            .unwrap();
        prompts
            .add("echo-guidance", 1, PromptTarget::System, Some(feature), |_| {
                "Echo text".into()
            })
            .unwrap();
        let features = crate::features::standard_snapshot();
        let request = PromptRequest {
            session_id: "scope-test".into(),
            topic_id: None,
        };
        let frozen_tools = tools.snapshot(local, &features);
        let frozen_prompt = prompts.render(&features, &request);
        assert!(frozen_tools.get("echo").is_some());
        assert_eq!(frozen_prompt.system, "Echo text");
        assert!(tools.snapshot(sibling, &features).get("echo").is_none());
        assert!(prompts
            .render(&crate::features::FeatureSnapshot::default(), &request)
            .system
            .is_empty());

        drop(tool_reg);
        assert!(tools.snapshot(local, &features).get("echo").is_none());

        let wrong_scope = ToolInvocationContext::new(sibling, &features);
        let input = json!({"text": "original snapshot"});
        let denied = frozen_tools.execute("echo", &input, &wrong_scope).await;
        assert_eq!(
            denied.outcome,
            miumiu_core::tool::ToolOutcome::RejectedBeforeDispatch
        );
        let original = ToolInvocationContext::new(local, &features);
        let allowed = frozen_tools.execute("echo", &input, &original).await;
        assert_eq!(allowed.output, input);
    }

    /// File tools refuse every protected path; a shell reads only `~/.ssh` of
    /// them (SSH Git), and an external agent is kept only out of the daemon's own.
    #[test]
    fn of_the_protected_paths_a_shell_reads_only_the_ssh_keys() {
        let paths = RuntimePaths::resolve("/owner/.miumiu");
        let protected = protected_paths(&paths, Some(Path::new("/owner")));
        let of = |protection| -> Vec<PathBuf> {
            protected.iter().filter(|entry| entry.protection == protection).map(|entry| entry.path.clone()).collect()
        };
        assert_eq!(of(Protection::DaemonOwned), [PathBuf::from("/owner/.miumiu")]);
        let credentials = [".codex", ".aws", ".gnupg", ".config/gcloud", ".gemini", ".claude", ".claude.json", ".netrc"];
        assert_eq!(of(Protection::Credential), credentials.map(|name| Path::new("/owner").join(name)));
        assert_eq!(of(Protection::ShellReadable), [PathBuf::from("/owner/.ssh")]);
        assert_eq!(protected_paths(&paths, None).len(), 1);
        assert_eq!(exempt_paths(&paths), [PathBuf::from("/owner/.miumiu/workspace")]);
    }

    /// The data root is protected as a whole: what no list names, the config staged
    /// before its rename, a backup an older version left, the desktop's log and data,
    /// is as far out of a confined process's reach (an external agent's too) as
    /// `config.json`, while the default workspace in it works for the file tools and
    /// a shell alike. Runs the real `sandbox-exec`.
    #[tokio::test]
    async fn the_data_root_but_its_default_workspace_is_out_of_every_confined_process() {
        use crate::tools::sandbox::Sandbox;
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().join(".miumiu").to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let root = Path::new(&paths.root);
        let workspace = PathBuf::from(&paths.default_workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(root.join("desktop")).unwrap();
        for (name, text) in [("config.json", "sk-config"), (".config-1.tmp", "sk-staged"), ("config.1.bak", "sk-legacy"), ("miumiu.log", "sk-log")] {
            std::fs::write(root.join(name), text).unwrap();
        }
        let protected = protected_paths(&paths, Some(&tmp.path().join("home")));
        let processes = crate::tools::confinement::ProcessPolicy::default();
        let sandbox = Sandbox::protecting(workspace.clone(), Default::default(), &protected, &exempt_paths(&paths), processes).unwrap();
        let around = sandbox.rebind(tmp.path().to_path_buf(), Default::default()).unwrap();
        assert!(around.jail(".miumiu/workspace/notes.txt").is_ok());
        for refused in [".miumiu/config.1.bak", ".miumiu/.config-1.tmp", ".miumiu/desktop/x", ".miumiu/miumiu.log"] {
            assert!(around.jail(refused).unwrap_err().to_string().contains("protected"), "{refused}");
        }
        let run = |confinement: crate::tools::confinement::Confinement, cwd: PathBuf, script: String| async move {
            let output = confinement.command("/bin/sh").arg("-c").arg(script).env("PATH", "/usr/bin:/bin").current_dir(cwd).output().await.unwrap();
            (output.status.success(), format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)))
        };
        // Swapping the workspace for a symlink into the data root would make it what
        // the next startup exempts, so the workspace itself stays in place.
        let swap = format!("mv {0} {1}/moved || rm -r {0}", workspace.display(), tmp.path().display());
        for confinement in [sandbox.shell_confinement(None).unwrap(), sandbox.agent_confinement().unwrap()] {
            for denied in ["cat ../config.json", "cat ../config.1.bak", "cat ../.config-1.tmp", "ln ../.config-1.tmp kept && cat kept", "cat ../miumiu.log", "touch ../desktop/x", "ls ..", &swap] {
                let (ok, output) = run(confinement.clone(), workspace.clone(), denied.to_string()).await;
                assert!(!ok && output.contains("Operation not permitted") && !output.contains("sk-"), "{denied}: {output}");
            }
            let (ok, output) = run(confinement, workspace.clone(), "cd . && realpath . && echo x > a && mkdir d && mv a d/b && cat d/b && rm -r d".into()).await;
            assert!(ok && output.ends_with("x\n"), "{output}");
        }
        // Were it swapped anyway (by the owner, or while no confinement held it), a
        // startup over the symlink exempts its own path, not where it points.
        std::fs::write(root.join("state-v2/memory-operator.capability"), "sk-capability").unwrap();
        std::fs::rename(&workspace, tmp.path().join("moved")).unwrap();
        for target in [root.to_path_buf(), root.join("state-v2")] {
            let _ = std::fs::remove_file(&workspace);
            std::os::unix::fs::symlink(&target, &workspace).unwrap();
            let processes = crate::tools::confinement::ProcessPolicy::default();
            let swapped = Sandbox::protecting(workspace.clone(), Default::default(), &protected, &exempt_paths(&paths), processes).unwrap();
            for name in ["config.json", "memory-operator.capability", "notes.txt"] {
                assert!(swapped.jail(name).unwrap_err().to_string().contains("protected"), "{name} through {}", target.display());
            }
            let (ok, output) = run(swapped.shell_confinement(None).unwrap(), target.clone(), "cat config.json || cat memory-operator.capability".into()).await;
            assert!(!ok && output.contains("Operation not permitted") && !output.contains("sk-"), "{}: {output}", target.display());
        }
    }

    /// Without a working sandbox-exec no shell is registered; the file tools are.
    #[cfg(feature = "feature-shell")]
    #[tokio::test]
    async fn no_shell_is_registered_without_process_confinement() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(temp.path().join("state")).unwrap());
        let database = Arc::new(crate::runtime::context::open_database(temp.path().join("context")).unwrap());
        let context = ContextCoordinator::new(database, store).unwrap();
        let features = crate::features::standard_snapshot();
        let compiled = [crate::features::PROCESS_SHELL, crate::features::WORKSPACE_READ];
        let registered = |processes| {
            let sandbox = crate::tools::sandbox::Sandbox::protecting(temp.path().to_path_buf(), Default::default(), &[], &[], processes).unwrap();
            let tools = ToolRegistry::new();
            let mut cleanup = CompositionCleanup::new();
            register_native_feature_tools(&compiled, &sandbox, &context, &tools, &mut cleanup).unwrap();
            let names: Vec<String> = tools.snapshot(FeatureScopeId::GLOBAL, &features).list_tools().into_iter().map(|tool| tool.name).collect();
            names
        };
        use crate::tools::confinement::ProcessPolicy;
        let unconfined = registered(ProcessPolicy::probe("/nonexistent/sandbox-exec".into(), Vec::new()).await);
        assert!(!unconfined.iter().any(|name| name == "shell") && unconfined.iter().any(|name| name == "read"), "{unconfined:?}");
        let confined = registered(ProcessPolicy::default());
        assert!(confined.iter().any(|name| name == "shell"), "{confined:?}");
    }

    #[cfg(feature = "feature-mcp")]
    #[tokio::test]
    async fn mcp_discovers_and_calls_a_tool_without_graph() {
        use crate::features::{FeatureProfile, EXTENSION_MCP};

        struct McpBundle;
        impl Bundle for McpBundle {
            fn name() -> &'static str { "mcp-only" }
            fn compiled_features() -> &'static [&'static str] { &[EXTENSION_MCP] }
            fn compiled_providers() -> &'static [ProviderId] { &[] }
            fn default_profile() -> FeatureProfile {
                let mut profile = crate::features::standard_profile();
                profile.features.retain(|entry| entry.feature.as_str() == EXTENSION_MCP);
                profile
            }
        }

        let server = crate::mcp::client::testing::echo_server().await;
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(&paths.config, json!({
            "llm": {"providers": {}, "routing": {}},
            "mcp": {"servers": {"remote": {"url": server.url}}}
        }).to_string()).unwrap();

        let composition = CoreComposition::start::<McpBundle>(&paths).await.unwrap();
        assert!(composition.graph.is_none());
        assert!(composition.mcp.is_some());
        let features = composition.sessions.default_features();
        let tools = composition.tools.snapshot(FeatureScopeId::GLOBAL, features);
        let name = "mcp__remote__echo";
        assert_eq!(tools.get(name).unwrap().feature.as_str(), EXTENSION_MCP);
        let context = ToolInvocationContext::new(FeatureScopeId::GLOBAL, features);
        let response = tools.execute(name, &json!({"text": "hello"}), &context).await;
        assert!(response.success, "{response:?}");
        assert_eq!(response.output["content"][0]["text"], "hello");
        composition.shutdown().await.unwrap();
    }

    #[cfg(feature = "bundle-standard")]
    async fn check_runtime_profile(id: &str, grants: &[&str], expected: &[&str], upkeep: bool) {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let profile = crate::features::FeatureProfile {
            id: id.into(),
            revision: 1,
            features: grants.iter().map(|grant| miumiu_core::ProfileFeature {
                feature: FeatureId::new(*grant).unwrap(),
                config: serde_json::Value::Null,
            }).collect(),
        };
        // Both extensions supply real tools to filter, even for the minimal profile.
        let skill = Path::new(&paths.skills_dir).join("Demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: Demo\ndescription: Demo skill\n---\nRead me").unwrap();
        let server = crate::mcp::client::testing::echo_server().await;
        std::fs::write(&paths.config, json!({
            "llm": {"providers": {}, "routing": {}},
            "agents": crate::runtime::config::AgentProfilesConfig::from_profile(profile.clone()),
            "mcp": {"servers": {"remote": {"url": server.url}}},
            "memory": {"distill": {"enabled": true}}
        }).to_string()).unwrap();

        let composition = CoreComposition::start::<StandardBundle>(&paths).await.unwrap();
        let scope = FeatureScopeId::GLOBAL;
        let registered = composition.tools.snapshot(scope, &crate::features::standard_snapshot());
        assert!(registered.get("mcp__remote__echo").is_some());
        assert!(registered.get("skill_read").is_some());
        let features = composition.sessions.default_features();
        assert_eq!(features.as_ref(), &profile.snapshot().unwrap());
        let tools = composition.tools.snapshot(scope, features).list_tools();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, expected);
        assert_eq!(composition.cleanup.memory_upkeep.is_some(), upkeep);
        assert_eq!(composition.distill_enabled, upkeep);
        composition.shutdown().await.unwrap();
    }

    #[cfg(feature = "bundle-standard")]
    #[tokio::test]
    async fn runtime_profile_minimal_only_offers_workspace_tools() {
        use crate::features::{WORKSPACE_READ, WORKSPACE_WRITE};
        check_runtime_profile(
            "minimal",
            &[WORKSPACE_READ, WORKSPACE_WRITE],
            &["edit", "glob", "grep", "read", "write"],
            false,
        ).await;
    }

    #[cfg(feature = "bundle-standard")]
    #[tokio::test]
    async fn runtime_profile_research_reads_with_web_memory_and_skills() {
        use crate::features::{EXTENSION_SKILLS, KNOWLEDGE_MEMORY, NETWORK_WEB, WORKSPACE_READ};
        check_runtime_profile(
            "research",
            &[WORKSPACE_READ, NETWORK_WEB, KNOWLEDGE_MEMORY, EXTENSION_SKILLS],
            &["context", "glob", "grep", "read", "skill_read", "web_fetch", "web_search"],
            true,
        ).await;
    }

    #[test]
    fn default_bundle_profile_contains_only_compiled_features() {
        let snapshot = DefaultBundle::default_profile().snapshot().unwrap();
        for feature in snapshot.grants.keys() {
            assert!(
                DefaultBundle::compiled_features().contains(&feature.as_str()),
                "{feature} is not compiled into {}",
                DefaultBundle::name()
            );
        }
    }

    #[tokio::test]
    async fn feature_instance_ids_are_rejected_before_runtime_stores_open() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        let profile = DefaultBundle::default_profile();
        let mut agents =
            serde_json::to_value(crate::runtime::config::AgentProfilesConfig::from_profile(profile.clone())).unwrap();
        // An older config's entry naming an instance other than its feature.
        agents["profiles"][profile.id.as_str()]["features"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["feature"] == crate::features::WORKSPACE_READ)
            .unwrap()["id"] = json!("project-read");
        let config = json!({
            "llm": {
                "providers": {"openai": {"apiKey":"test","baseUrl":"http://127.0.0.1:1"}},
                "routing": {
                    "chat": {"provider":"openai","model":"gpt-4o"},
                    "general": {"provider":"openai","model":"gpt-4o"}
                }
            },
            "agents": agents
        });
        std::fs::write(&paths.config, config.to_string()).unwrap();
        let error = match CoreComposition::start::<DefaultBundle>(&paths).await {
            Err(error) => error,
            Ok(core) => {
                core.shutdown().await.unwrap();
                panic!("a feature instance id must fail before publishing agents")
            }
        };
        assert!(error.to_string().contains("project-read"), "{error}");
        assert!(!Path::new(&paths.runtime_store_dir).exists());
        assert!(!Path::new(&paths.memory_store_dir).exists());
    }

    #[tokio::test]
    async fn unknown_work_storage_is_rejected_before_context_recovery_even_without_work_grants() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let mut profile = DefaultBundle::default_profile();
        profile.features.retain(|f| f.feature.as_str() != crate::features::ORCHESTRATION_WORK);
        assert!(!profile
            .snapshot()
            .unwrap()
            .contains_feature_id(crate::features::ORCHESTRATION_WORK));
        let route = json!({"provider":"openai","model":"gpt-4o"});
        std::fs::write(&paths.config, json!({
            "agents":crate::runtime::config::AgentProfilesConfig::from_profile(profile),
            "llm":{"providers":{"openai":{"apiKey":"test","baseUrl":"http://127.0.0.1:1"}},
                "routing":{"chat":route,"general":route}}
        }).to_string()).unwrap();
        let state = RuntimeStore::open(&paths.runtime_store_dir).unwrap();
        let header = json!({"version":u32::MAX,"owner":"local-user"});
        state
            .state()
            .put("runtime.work_v1", "meta/schema", header.clone())
            .unwrap();
        drop(state);
        let error = match CoreComposition::start::<DefaultBundle>(&paths).await {
            Err(error) => error,
            Ok(core) => {
                core.shutdown().await.unwrap();
                panic!("future work data must reject startup");
            }
        };
        assert!(
            error
                .to_string()
                .contains("work schema 4294967295 is unsupported"),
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
                        "openai": {
                            "apiKey": "test",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openai", "model": "gpt-4o" },
                        "general": { "provider": "openai", "model": "gpt-4o" }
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
        #[cfg(feature = "feature-work")]
        assert_eq!(
            composition.work.is_some(),
            DefaultBundle::default_profile()
                .snapshot()
                .unwrap()
                .contains_feature_id(crate::features::ORCHESTRATION_WORK)
        );
        let features = DefaultBundle::default_profile().snapshot().unwrap();
        let memory = DefaultBundle::compiled_features().contains(&crate::features::KNOWLEDGE_MEMORY);
        let tools = composition.tools.snapshot(FeatureScopeId::GLOBAL, &features).list_tools();
        // Each tool declares what asking before its effect would be about
        // where it is registered; any other is a command.
        use crate::tools::types::ApprovalClass;
        let classes: Vec<_> = tools.iter().map(|tool| (tool.name.as_str(), tool.effect.approval)).collect();
        let declared: Vec<_> = tools
            .iter()
            .map(|tool| {
                let class = match tool.name.as_str() {
                    "write" | "edit" => ApprovalClass::WorkspaceEdit,
                    "delegate" => ApprovalClass::Child,
                    "work_intake" => ApprovalClass::Internal,
                    _ => ApprovalClass::Command,
                };
                (tool.name.as_str(), class)
            })
            .collect();
        assert_eq!(classes, declared);
        for (name, feature) in [("write", crate::features::WORKSPACE_WRITE), ("delegate", crate::features::ORCHESTRATION_DELEGATE)] {
            let granted = DefaultBundle::compiled_features().contains(&feature) && features.contains_feature_id(feature);
            assert_eq!(tools.iter().any(|tool| tool.name == name), granted, "{name}");
        }
        // The shell is offered only where the startup probe found sandbox-exec working.
        let shell = DefaultBundle::compiled_features().contains(&crate::features::PROCESS_SHELL)
            && features.contains_feature_id(crate::features::PROCESS_SHELL);
        assert_eq!(tools.iter().any(|tool| tool.name == "shell"), shell && composition.sandbox.confines_processes());
        // The context tool comes with knowledge/memory.
        assert_eq!(
            tools.iter().any(|tool| tool.name == "context"),
            memory && features.contains_feature_id(crate::features::KNOWLEDGE_MEMORY)
        );
        // The memory upkeep task runs where knowledge/memory is compiled and granted.
        #[cfg(feature = "feature-memory")]
        assert_eq!(composition.cleanup.memory_upkeep.is_some(), memory);
        // Only reading the public web feeds the memory distiller.
        let distillable: Vec<String> = tools
            .into_iter()
            .filter(|tool| tool.distillable)
            .map(|tool| tool.name)
            .collect();
        let web = DefaultBundle::compiled_features().contains(&crate::features::NETWORK_WEB);
        let expected: &[&str] = if web { &["web_fetch", "web_search"] } else { &[] };
        assert_eq!(distillable, expected);
        composition.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn only_configured_harness_ids_are_reserved_and_routed() {
        let switched = [
            (json!({}), vec!["builtin"]),
            (json!({ "harnesses": {
                "codex": { "kind":"codex", "command": "/nonexistent/codex" },
                "other": { "kind":"claude", "command": "/nonexistent/claude" }
            }}), vec!["builtin", "codex", "other"]),
        ];
        for (switches, routed) in switched {
            let temp = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::resolve(temp.path().to_string_lossy().as_ref());
            paths.bootstrap_directories().unwrap();
            let mut config = json!({
                "llm": {
                    "providers": { "openai": { "apiKey": "test", "baseUrl": "http://127.0.0.1:1" } },
                    "routing": {
                        "chat": { "provider": "openai", "model": "gpt-4o" },
                        "general": { "provider": "openai", "model": "gpt-4o" }
                    }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::from_profile(DefaultBundle::default_profile())
            });
            config.as_object_mut().unwrap().extend(switches.as_object().unwrap().clone());
            std::fs::write(&paths.config, config.to_string()).unwrap();

            let composition = CoreComposition::start::<DefaultBundle>(&paths).await.unwrap();
            let harness = composition.cleanup.harness.as_ref().map(|(harness, _)| harness.clone()).unwrap();
            let decision = harness.candidates(&crate::harness::HarnessSelection::default()).await;
            let ids: Vec<String> = decision.candidates.into_iter().map(|candidate| candidate.profile_id).collect();
            assert_eq!(ids, routed, "{switches}");
            let taken = serde_json::from_value(json!({ "id": "codex", "revision": 0 })).unwrap();
            assert_eq!(harness.save_profile(taken).is_err(), routed.contains(&"codex"), "{switches}");
            composition.shutdown().await.unwrap();
        }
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
