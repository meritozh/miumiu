//! The daemon's single-store composition. The host owns all background
//! work. A stream owns a subscription, never the kernel or its lease.
mod capabilities;
mod projects;
pub(crate) use projects::{Project, ProjectError};
mod session;
mod settings;

use super::{
    host::{self, McpRuntimeServices},
    session_tools,
};
use crate::{
    agents::acp,
    kernel::{ports::SystemClock, Drivers, Kernel, ModePolicy},
    llm::{magpie::Upstream, registry::Registry, router::LlmRouter},
    memory::MemoryUpkeep,
    prompt::SessionPrompts,
    tools::{registry::ToolRegistry, sandbox::Sandbox},
};
use anyhow::{Context, Result};
use miumiu_core::{
    capabilities::OntologyStatus,
    memory::DistillationHealth,
    permission::{Bound, DriverModes, Reach, RuntimeMode, RuntimeModes},
    profiles::{KNOWLEDGE_MEMORY, KNOWLEDGE_ONTOLOGY, WORKSPACE_READ},
    FeatureSnapshot,
};
use plugin_config::{AppConfig, OntologyConfig, RuntimePaths};
pub use session::{SessionAgent, SessionOptions};
use std::{collections::BTreeMap, future::Future, path::Path, sync::Arc};
use tokio::sync::watch;
use tokio_util::{
    sync::{CancellationToken, DropGuard},
    task::TaskTracker,
};

pub struct Composition {
    _guard: DropGuard,
    paths: RuntimePaths,
    settings: Arc<tokio::sync::watch::Sender<u64>>,
    distillation_health: tokio::sync::watch::Receiver<DistillationHealth>,
    upkeep: bool,
    settings_writer: std::sync::Mutex<()>,
    stop: CancellationToken,
    tasks: TaskTracker,
    kernel: Arc<Kernel>,
    config: Arc<AppConfig>,
    router: Arc<LlmRouter>,
    sandbox: Arc<Sandbox>,
    features: FeatureSnapshot,
    prompts: SessionPrompts,
    skills: crate::skills::SkillCatalog,
    mcp: McpRuntimeServices,
    ontology: Option<watch::Receiver<OntologyStatus>>,
}

impl Composition {
    #[cfg(test)]
    pub(crate) async fn start_with(paths: &RuntimePaths, upstream: Upstream) -> Result<Self> {
        Self::start(paths, upstream).await
    }

    pub async fn start(paths: &RuntimePaths, upstream: Upstream) -> Result<Self> {
        Self::start_with_alignment(
            paths,
            upstream,
            Arc::new(crate::memory::FactCard),
            #[cfg(test)]
            |_, _| {},
        ).await
    }

    async fn start_with_alignment(
        paths: &RuntimePaths,
        upstream: Upstream,
        alignment: Arc<dyn miumiu_core::alignment::AlignmentProvider>,
        #[cfg(test)] configure: impl FnOnce(&mut Drivers, &Arc<ToolRegistry>),
    ) -> Result<Self> {
        paths.bootstrap_directories()?;
        let config = host::config(paths)?;
        let features = config.agents.default_snapshot()?;
        let registry = Registry::new(&config.llm, &config.magpie);
        let router = Arc::new(LlmRouter::new(Arc::new(registry), upstream));
        let sandbox = host::sandbox(paths, &config).await?;
        let tools = Arc::new(ToolRegistry::new());
        let roots = host::skill_roots(paths, &config);
        let (tool_host, skills) = session_tools(tools.clone(), sandbox.clone(), &roots)?;
        let prompts = SessionPrompts::new(&config.standing_orders, &skills)?;
        let drivers = bindings(&config, &features, &sandbox, &router, tool_host, alignment);
        #[cfg(test)]
        let drivers = {
            let mut drivers = drivers;
            configure(&mut drivers, &tools);
            drivers
        };
        let (kernel, mcp) = start_kernel(paths, &config, &tools, drivers).await?;
        let stop = kernel.host_token();
        let upkeep = features.contains_feature_id(KNOWLEDGE_MEMORY).then(|| {
            MemoryUpkeep::new(router.clone(), tools.clone(), config.memory.clone())
        });
        let (discovery, ontology) = config
            .ontology
            .clone()
            .filter(|_| features.contains_feature_id(KNOWLEDGE_ONTOLOGY))
            .map(|config| {
                let (status, receiver) = watch::channel(OntologyStatus::Connecting);
                ((config, status), receiver)
            })
            .unzip();
        let app = Self {
            upkeep: upkeep.is_some(),
            distillation_health: upkeep.as_ref().map_or_else(
                || tokio::sync::watch::channel(DistillationHealth::default()).1,
                MemoryUpkeep::health,
            ),
            _guard: stop.clone().drop_guard(),
            paths: paths.clone(),
            settings: Arc::new(tokio::sync::watch::channel(0).0),
            settings_writer: std::sync::Mutex::new(()),
            stop,
            tasks: TaskTracker::new(),
            kernel,
            config,
            router,
            sandbox,
            features,
            prompts,
            skills,
            mcp,
            ontology,
        };
        app.start_background(tools, upkeep, discovery);
        Ok(app)
    }

    fn start_background(
        &self,
        tools: Arc<ToolRegistry>,
        upkeep: Option<MemoryUpkeep>,
        discovery: Option<(OntologyConfig, watch::Sender<OntologyStatus>)>,
    ) {
        let router = self.router.clone();
        let revisions = self.settings.clone();
        self.spawn(move |stop| settings::keep_models(router, revisions, stop));
        let mcp = self.mcp.clone();
        let registry = tools.clone();
        self.spawn(move |stop| async move {
            tokio::select! {
                biased;
                _ = stop.cancelled() => {}
                _ = mcp.reconnect(registry) => {}
            }
        });
        if let Some((config, status)) = discovery {
            let registry = tools.clone();
            self.spawn(move |stop| crate::ontology::run(config, registry, status, stop));
        }
        if let Some(upkeep) = upkeep {
            let kernel = self.kernel.clone();
            self.spawn(move |stop| upkeep.run(kernel, stop));
        }
    }

    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn registry(&self) -> &Arc<Registry> {
        self.router.registry()
    }

    pub fn distillation_state(&self) -> miumiu_core::memory::DistillationState {
        use miumiu_core::memory::DistillationState;
        if !self.config.memory.distill.enabled {
            return DistillationState::Disabled;
        }
        if crate::memory::distill::distill_task(self.registry()).is_none() {
            return DistillationState::Unrouted;
        }
        DistillationState::Active(self.distillation_health.borrow().clone())
    }

    pub fn skills(&self) -> &[crate::skills::SkillPackage] {
        &self.skills.packages
    }

    pub async fn mcp_status(&self) -> Vec<crate::mcp::client::McpConnectionStatus> {
        self.mcp.manager.get_statuses().await
    }

    pub fn workspace(&self) -> &Path {
        self.sandbox.root()
    }

    pub fn features(&self) -> &FeatureSnapshot {
        &self.features
    }

    /// The server loop can request cancellation before draining its own
    /// handlers. Individual writers receive child tokens via spawn.
    pub fn cancellation(&self) -> CancellationToken {
        self.stop.clone()
    }

    pub fn spawn<F>(&self, task: impl FnOnce(CancellationToken) -> F) -> tokio::task::JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn(task(self.stop.child_token()))
    }

    pub async fn shutdown(self) -> Result<()> {
        Arc::new(self).shutdown_shared().await
    }

    pub(crate) async fn shutdown_shared(self: Arc<Self>) -> Result<()> {
        self.stop.cancel();
        self.tasks.close();
        self.tasks.wait().await;
        let app = Arc::try_unwrap(self)
            .map_err(|_| anyhow::anyhow!("composition still held after draining tracked tasks"))?;
        let kernel_result = match Arc::try_unwrap(app.kernel) {
            Ok(kernel) => kernel.shutdown().await.map_err(anyhow::Error::from),
            Err(_) => Err(anyhow::anyhow!(
                "kernel still held after draining tracked tasks"
            )),
        };
        let disconnect = app.mcp.manager.disconnect_all().await;
        match (kernel_result, disconnect) {
            (Err(kernel), Err(mcp)) => {
                Err(kernel.context(format!("MCP disconnect also failed: {mcp:#}")))
            }
            (kernel, mcp) => kernel.and(mcp),
        }
    }
}

fn bindings(
    config: &AppConfig,
    features: &FeatureSnapshot,
    sandbox: &Arc<Sandbox>,
    router: &Arc<LlmRouter>,
    tool_host: crate::tools::host::SessionToolHost,
    alignment: Arc<dyn miumiu_core::alignment::AlignmentProvider>,
) -> Drivers {
    let env = acp::Env {
        vars: std::env::vars_os().collect(),
        home: dirs::home_dir(),
    };
    let reach = Reach::of(features);
    let turn_limits = config.agents.run_budget.to_runtime();
    let mut external_modes = BTreeMap::new();
    let mut external = BTreeMap::new();
    for (id, driver) in acp::configured_drivers(&config.harnesses, &env, sandbox) {
        let traits = driver.traits();
        if !Drivers::permits_external(&turn_limits)
            || !features.contains_feature_id(WORKSPACE_READ)
            || (traits.needs_shell && !reach.shell)
        {
            continue;
        }
        external_modes.insert(id.clone(), traits.modes);
        external.insert(id, driver as Arc<dyn crate::kernel::ports::ExternalAgent>);
    }
    let windows = router.clone();
    Drivers {
        alignment,
        modes: Arc::new(ModePolicy {
            bound: Bound::ceiling(config.max_runtime_mode),
            builtin: DriverModes::Runtime(RuntimeModes::of(&[
                RuntimeMode::ApprovalRequired,
                RuntimeMode::AutoAcceptEdits,
                RuntimeMode::FullAccess,
            ])),
            external: external_modes,
        }),
        external,
        tools: Arc::new(tool_host),
        model: router.clone(),
        clock: Arc::new(SystemClock),
        turn_limits,
        input_tokens: Arc::new(move |model| windows.input_tokens(model)),
    }
}

async fn start_kernel(
    paths: &RuntimePaths,
    config: &AppConfig,
    tools: &ToolRegistry,
    drivers: Drivers,
) -> Result<(Arc<Kernel>, McpRuntimeServices)> {
    // Acquire the exclusive lease before starting any MCP process.
    let paths = paths.clone();
    let store = tokio::task::spawn_blocking(move || open_store(&paths)).await??;
    let mcp = McpRuntimeServices::connect(config).await;
    let startup = async {
        mcp.bridge.reconcile(tools).await?;
        let kernel = tokio::task::spawn_blocking(move || Kernel::start(store, drivers)).await??;
        Ok::<_, anyhow::Error>(kernel)
    }
    .await;
    let kernel = match startup {
        Ok(kernel) => Arc::new(kernel),
        Err(error) => {
            if let Err(cleanup) = mcp.manager.disconnect_all().await {
                return Err(error.context(format!("MCP rollback failed: {cleanup:#}")));
            }
            return Err(error);
        }
    };
    Ok((kernel, mcp))
}

fn open_store(paths: &RuntimePaths) -> Result<mmdb::Store> {
    super::reset::check_store_formats(paths)?;
    let root = Path::new(&paths.store_dir);
    let store = if root.try_exists()? {
        mmdb::Store::open(root)
    } else {
        mmdb::Store::create(root)
    };
    store.with_context(|| format!("opening the kernel store at {}", root.display()))
}

#[cfg(test)]
mod tests;
