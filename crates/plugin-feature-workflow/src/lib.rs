use crate::compile::compile_workflow_definition;
use mmdb::StateMutation;
use plugin_feature_memory::system::RuntimeMemoryHandle;
use plugin_graph::engine::{GraphEngine, GraphRunRequest};
use plugin_graph::model::{
    EffectClass, GraphDefinition, GraphLimits, GraphNode, GraphRun, GraphRunStatus, NodeExecution,
    NodeExecutionStatus, NodeKind, RetryPolicy as GraphRetryPolicy, GRAPH_SCHEMA_VERSION,
};
use plugin_llm::LlmRouter;
use plugin_store::RuntimeStore;
use plugin_tools::ToolRegistry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

pub mod compile;
pub mod event_sources;
// Rhai runtime moved to `plugin-graph` (Phase 7a) to break the crate cycle.
pub use plugin_graph::rhai_runtime;
pub use plugin_graph::{RhaiWorkflowEngine, WorkflowStep, MAX_MEMORY_RECALL_LIMIT};

const NS_WORKFLOWS: &str = "runtime.workflows";
const NS_WORKFLOW_RUNS: &str = "runtime.workflow_runs";
const NS_WORKFLOW_RUN_DEFINITIONS: &str = "runtime.workflow_run_definitions";
const NS_WORKFLOW_STEPS: &str = "runtime.workflow_steps";
const NS_DATASOURCE_CURSORS: &str = "runtime.datasource_cursors";
const NS_WORKFLOW_RUN_INDEXES: &str = "runtime.workflow_run_indexes";
const WORKFLOW_RUN_INDEX_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDefinition {
    pub id: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<WorkflowSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Value>,
    #[serde(default)]
    pub datasources: Vec<WorkflowDatasource>,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
    #[serde(default)]
    pub retry: RetryPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSchedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDatasource {
    pub id: String,
    #[serde(flatten)]
    pub config: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryPolicy {
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunSummary {
    pub run_id: String,
    pub workflow_id: String,
    pub status: String,
    pub started_at_ts: i64,
    pub completed_at_ts: Option<i64>,
    pub output: Option<Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct WorkflowActivityIndex {
    schema_version: u32,
    workflow_id: String,
    latest_started_at_ts: Option<i64>,
    unresolved_run_ids: Vec<String>,
}

impl WorkflowActivityIndex {
    fn new(workflow_id: &str) -> Self {
        Self {
            schema_version: WORKFLOW_RUN_INDEX_SCHEMA_VERSION,
            workflow_id: workflow_id.to_string(),
            latest_started_at_ts: None,
            unresolved_run_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct WorkflowHistoryIndexEntry {
    schema_version: u32,
    workflow_id: String,
    run_id: String,
    started_at_ts: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowLoadReport {
    pub definitions: Vec<WorkflowDefinition>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowStartupReconciliationReport {
    /// Legacy summaries refreshed from a durable graph checkpoint.
    pub reconciled_run_ids: Vec<String>,
    /// Legacy summaries whose durable graph record was missing and which were
    /// therefore failed closed.
    pub orphaned_run_ids: Vec<String>,
    /// Durable graph runs that are still active and must be driven by the
    /// graph recovery path before their legacy projection can be refreshed.
    pub active_run_ids: Vec<String>,
    /// Per-run reconciliation failures that should not prevent other durable
    /// workflow history from being repaired.
    pub diagnostics: Vec<String>,
}

#[derive(Clone)]
pub struct WorkflowRunner {
    definitions: Arc<Vec<WorkflowDefinition>>,
    diagnostics: Arc<Vec<String>>,
    store: Arc<RuntimeStore>,
    graph_engine: Arc<GraphEngine>,
    locks: Arc<std::sync::Mutex<HashSet<String>>>,
    active_drivers: Arc<AtomicUsize>,
    drivers_idle: Arc<Notify>,
    rhai: Arc<RhaiWorkflowEngine>,
    rhai_scripts: Arc<Vec<rhai_runtime::RhaiScriptInfo>>,
    rhai_paths: Arc<Vec<String>>,
}

pub struct WorkflowRuntimeDependencies {
    pub store: Arc<RuntimeStore>,
    pub registry: Arc<ToolRegistry>,
    pub router: Arc<LlmRouter>,
    pub graph_engine: Arc<GraphEngine>,
    pub memory: RuntimeMemoryHandle,
    pub context: Option<Arc<plugin_context::ContextCoordinator>>,
    pub feature_scope: miumiu_core::FeatureScopeId,
    pub feature_snapshot: Arc<miumiu_core::FeatureSnapshot>,
}

impl WorkflowRunner {
    pub async fn load(
        paths: &[String],
        dependencies: WorkflowRuntimeDependencies,
    ) -> anyhow::Result<Self> {
        let WorkflowRuntimeDependencies {
            store,
            registry,
            router,
            graph_engine,
            memory,
            context,
            feature_scope,
            feature_snapshot,
        } = dependencies;
        let report = load_workflows(paths);
        for definition in &report.definitions {
            persist_workflow_definition(store.as_ref(), definition).await?;
        }
        // Legacy stores predate the per-workflow indexes, and an interrupted
        // cross-namespace summary/index update intentionally fails closed.
        // Rebuild once at startup so steady-state admission, scheduling, and
        // bounded history reads never scan all historical workflow runs.
        repair_workflow_run_indexes(store.as_ref(), graph_engine.store())?;

        let rhai = RhaiWorkflowEngine::new(
            memory,
            registry.clone(),
            router.clone(),
            feature_scope,
            feature_snapshot,
        );
        let rhai = Arc::new(match context {
            Some(context) => rhai.with_context(context),
            None => rhai,
        });
        let rhai_scripts = Arc::new(RhaiWorkflowEngine::list_scripts(paths));

        Ok(Self {
            definitions: Arc::new(report.definitions),
            diagnostics: Arc::new(report.diagnostics),
            store,
            graph_engine,
            locks: Arc::new(std::sync::Mutex::new(HashSet::new())),
            active_drivers: Arc::new(AtomicUsize::new(0)),
            drivers_idle: Arc::new(Notify::new()),
            rhai,
            rhai_scripts,
            rhai_paths: Arc::new(paths.to_vec()),
        })
    }

    pub fn definitions(&self) -> &[WorkflowDefinition] {
        &self.definitions
    }

    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// List discovered Rhai workflow scripts.
    pub fn rhai_scripts(&self) -> &[rhai_runtime::RhaiScriptInfo] {
        &self.rhai_scripts
    }

    /// Execute a named Rhai workflow script.
    pub async fn run_rhai(&self, name: &str) -> anyhow::Result<serde_json::Value> {
        for path in self.rhai_paths.iter() {
            let dir = PathBuf::from(path);
            let script_path = dir.join(format!("{name}.rhai"));
            if script_path.exists() {
                let script = tokio::fs::read_to_string(&script_path).await?;
                return self.run_rhai_graph(&script, name).await;
            }
        }
        anyhow::bail!("rhai workflow not found: {name}")
    }

    /// Execute an inline Rhai script string.
    pub async fn run_rhai_inline(&self, script: &str) -> anyhow::Result<serde_json::Value> {
        self.run_rhai_graph(script, "inline").await
    }

    /// Access the underlying Rhai engine (for advanced use / testing).
    pub fn rhai_engine(&self) -> &Arc<RhaiWorkflowEngine> {
        &self.rhai
    }

    async fn run_rhai_graph(&self, script: &str, name: &str) -> anyhow::Result<serde_json::Value> {
        // Rhai remains an opaque, non-idempotent compatibility node. Serialize
        // admission in-process, then consult durable graph history so a
        // cancelled API/event-dispatch future cannot start the same effects a
        // second time while the runtime-owned graph driver is still active.
        let _lock_guard = WorkflowLockGuard::acquire(self.locks.clone(), format!("rhai:{name}"))?;
        let thread_id = format!("workflow:rhai:{name}");
        if let Some(unresolved) = self
            .graph_engine
            .store()
            .list_runs(usize::MAX)?
            .into_iter()
            .map(|stored| stored.value)
            .find(|run| {
                run.thread_id == thread_id && graph_workflow_status_is_unresolved(run.status)
            })
        {
            anyhow::bail!(
                "Rhai workflow '{name}' has unresolved durable graph run '{}' with status {:?}; \
                 resolve, resume, or cancel it before rerunning",
                unresolved.run_id,
                unresolved.status
            );
        }

        let graph = rhai_compatibility_graph(name, script);
        // Create the durable Planned record before starting the owned driver.
        // If this request is cancelled after creation, the admission check
        // above will still observe and block on that run.
        let created = self
            .graph_engine
            .create_run(GraphRunRequest::new(
                thread_id,
                graph,
                json!({"name": name}),
            ))
            .await?;
        let run = self.graph_engine.run_to_completion(&created.run_id).await?;
        if run.status != GraphRunStatus::Completed {
            anyhow::bail!(
                "Rhai workflow graph {} stopped with status {:?}: {}",
                run.run_id,
                run.status,
                run.error.as_deref().unwrap_or("no error detail")
            );
        }
        Ok(run
            .state
            .pointer("/nodes/rhai")
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn run_due(&self) -> Vec<anyhow::Result<WorkflowRunSummary>> {
        let mut results = Vec::new();
        let unresolved_workflow_ids =
            match unresolved_workflow_ids(self.store.as_ref(), self.graph_engine.store()) {
                Ok(ids) => ids,
                Err(error) => return vec![Err(error)],
            };
        for definition in self
            .definitions
            .iter()
            .filter(|definition| definition.enabled)
        {
            if unresolved_workflow_ids.contains(&definition.id) {
                continue;
            }
            match self.is_due(definition).await {
                Ok(true) => results.push(self.run_workflow(definition).await),
                Ok(false) => {}
                Err(error) => results.push(Err(error)),
            }
        }
        results
    }

    pub async fn run_once(&self, id: &str) -> anyhow::Result<WorkflowRunSummary> {
        let definition = self
            .definitions
            .iter()
            .find(|definition| definition.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown workflow: {id}"))?;
        if workflow_has_unresolved_run(self.store.as_ref(), self.graph_engine.store(), id)? {
            anyhow::bail!(
                "workflow '{id}' has an unresolved running, suspended, or effect-unknown run"
            );
        }
        self.run_workflow(definition).await
    }

    pub async fn list_runs(
        &self,
        workflow_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<WorkflowRunSummary>> {
        list_workflow_runs(self.store.as_ref(), workflow_id, limit).await
    }

    /// Repair unresolved legacy workflow summaries during startup.
    ///
    /// Graph recovery only reports graph runs that were active at the moment
    /// of restart. A crash can also leave a legacy summary as `running` after
    /// its graph checkpoint was already terminal, so startup must scan the
    /// legacy projection independently. Missing graph records are failed
    /// closed instead of leaving a permanent `running` summary.
    ///
    /// Active graph runs are reported but not projected here. The caller
    /// should hand those runs to the durable graph recovery driver, which will
    /// reconcile their legacy projection after execution stops.
    pub async fn reconcile_startup_runs(
        &self,
    ) -> anyhow::Result<WorkflowStartupReconciliationReport> {
        let mut report = WorkflowStartupReconciliationReport::default();
        let summaries = self
            .store
            .scan_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS)?
            .into_iter();

        for summary in summaries {
            let run_id = summary.run_id.clone();
            let graph_run = self.graph_engine.store().get_run(&run_id)?;
            let summary_unresolved = workflow_status_is_unresolved(&summary.status);
            let graph_unresolved = graph_run
                .as_ref()
                .is_some_and(|run| graph_workflow_status_is_unresolved(run.value.status));
            if !summary_unresolved && !graph_unresolved {
                continue;
            }
            let Some(graph_run) = graph_run else {
                let failed = orphaned_workflow_summary(
                    summary,
                    format!(
                        "workflow startup recovery found no durable graph run for legacy run \
                         '{run_id}'"
                    ),
                );
                persist_workflow_run_summary(
                    self.store.as_ref(),
                    self.graph_engine.store(),
                    &failed,
                )
                .await?;
                report.orphaned_run_ids.push(run_id);
                continue;
            };

            if matches!(
                graph_run.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning
            ) {
                report.active_run_ids.push(run_id);
                continue;
            }

            match self.reconcile_recovered_graph_run(&run_id).await {
                Ok(true) => report.reconciled_run_ids.push(run_id),
                Ok(false) => report.diagnostics.push(format!(
                    "workflow startup recovery lost legacy summary for graph run '{run_id}'"
                )),
                Err(error) => report
                    .diagnostics
                    .push(format!("workflow run '{run_id}': {error}")),
            }
        }

        Ok(report)
    }

    /// Rebuild the legacy workflow run/step/cursor projection for a graph run
    /// that was recovered independently by the durable graph engine.
    ///
    /// Returns `false` when the graph run is not owned by a declarative
    /// workflow, allowing the runtime to call this for every recovered run.
    pub async fn reconcile_recovered_graph_run(&self, run_id: &str) -> anyhow::Result<bool> {
        self.reconcile_recovered_graph_run_with_error(run_id, None)
            .await
    }

    pub async fn reconcile_recovered_graph_run_with_error(
        &self,
        run_id: &str,
        engine_error: Option<&str>,
    ) -> anyhow::Result<bool> {
        let Some(previous) = self
            .store
            .get_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS, run_id.as_bytes())?
        else {
            return Ok(false);
        };
        let Some(definition) = self
            .store
            .get_state::<WorkflowDefinition>(NS_WORKFLOW_RUN_DEFINITIONS, run_id.as_bytes())?
        else {
            let workflow_id = previous.workflow_id.clone();
            let failed = orphaned_workflow_summary(
                previous,
                format!(
                    "cannot reconcile workflow run '{run_id}': durable definition snapshot for \
                     '{workflow_id}' is missing"
                ),
            );
            persist_workflow_run_summary(self.store.as_ref(), self.graph_engine.store(), &failed)
                .await?;
            return Ok(true);
        };
        if definition.id != previous.workflow_id {
            let workflow_id = previous.workflow_id.clone();
            let snapshot_id = definition.id.clone();
            let failed = orphaned_workflow_summary(
                previous,
                format!(
                    "cannot reconcile workflow run '{run_id}': definition snapshot id \
                     '{snapshot_id}' does not match workflow id '{workflow_id}'"
                ),
            );
            persist_workflow_run_summary(self.store.as_ref(), self.graph_engine.store(), &failed)
                .await?;
            return Ok(true);
        }
        let graph_run = self
            .graph_engine
            .store()
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("recovered graph run '{run_id}' disappeared"))?
            .value;
        let executions = self
            .graph_engine
            .store()
            .list_node_executions(run_id)?
            .into_iter()
            .map(|stored| stored.value)
            .collect::<Vec<_>>();
        let projection = project_graph_run(
            &definition,
            previous.started_at_ts,
            &graph_run,
            &executions,
            engine_error,
        );
        for step in &projection.steps {
            persist_workflow_step(WorkflowStepRunRecord {
                store: self.store.as_ref(),
                run_id,
                definition: &definition,
                step: &definition.steps[step.step_index],
                idx: step.step_index,
                status: &step.status,
                started_at_ts: step.started_at_ts,
                completed_at_ts: step.completed_at_ts,
                output: step.output.as_ref(),
                error: step.error.as_deref(),
            })
            .await?;
        }
        if projection.summary.status == "completed" {
            persist_datasource_cursors(self.store.as_ref(), &definition, run_id).await?;
        }
        persist_workflow_run_summary(
            self.store.as_ref(),
            self.graph_engine.store(),
            &projection.summary,
        )
        .await?;
        Ok(true)
    }

    /// Hold the same per-workflow exclusion used by normal workflow drivers
    /// while an operator transition advances durable graph truth and refreshes
    /// its legacy workflow projection.
    ///
    /// Graph-native runs do not have a compatibility summary and therefore do
    /// not need a workflow lock.
    pub fn acquire_graph_projection_guard(
        &self,
        run_id: &str,
    ) -> anyhow::Result<Option<WorkflowLockGuard>> {
        let summary = self
            .store
            .get_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS, run_id.as_bytes())?;
        summary
            .map(|summary| WorkflowLockGuard::acquire(self.locks.clone(), summary.workflow_id))
            .transpose()
    }

    /// Reserve the legacy workflow lock synchronously, then drive and project
    /// one recovered graph in the background. This prevents the scheduler
    /// from launching the same workflow while recovery is still active.
    pub fn spawn_recovered_graph_run(
        self: &Arc<Self>,
        run_id: String,
        should_drive: bool,
    ) -> anyhow::Result<()> {
        let workflow_summary = self
            .store
            .get_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS, run_id.as_bytes())?;
        let guard = workflow_summary
            .as_ref()
            .map(|summary| {
                WorkflowLockGuard::acquire(self.locks.clone(), summary.workflow_id.clone())
            })
            .transpose()?;
        let runner = self.clone();
        let activity = self.driver_activity();
        tokio::spawn(async move {
            let _activity = activity;
            let engine_error = if should_drive {
                match runner.graph_engine.run_to_completion(&run_id).await {
                    Ok(run) => {
                        tracing::info!(
                            run_id = %run.run_id,
                            status = ?run.status,
                            "finished driving recovered graph run"
                        );
                        None
                    }
                    Err(error) => {
                        tracing::error!(
                            run_id = %run_id,
                            "failed to drive recovered graph run: {error}"
                        );
                        Some(error.to_string())
                    }
                }
            } else {
                None
            };
            if workflow_summary.is_some() {
                if let Err(error) = runner
                    .reconcile_recovered_graph_run_with_error(&run_id, engine_error.as_deref())
                    .await
                {
                    tracing::error!(
                        run_id = %run_id,
                        "failed to reconcile recovered workflow projection: {error}"
                    );
                }
            }
            drop(guard);
        });
        Ok(())
    }

    async fn is_due(&self, definition: &WorkflowDefinition) -> anyhow::Result<bool> {
        let Some(schedule) = &definition.schedule else {
            return Ok(false);
        };
        let Some(interval_seconds) = schedule.interval_seconds else {
            return Ok(false);
        };
        let Some(last_started) =
            last_workflow_run_started(self.store.as_ref(), &definition.id).await?
        else {
            return Ok(true);
        };
        let elapsed = chrono::Utc::now().timestamp_millis() - last_started;
        Ok(elapsed >= (interval_seconds as i64 * 1000))
    }

    async fn run_workflow(
        &self,
        definition: &WorkflowDefinition,
    ) -> anyhow::Result<WorkflowRunSummary> {
        let runner = self.clone();
        let definition = definition.clone();
        let activity = self.driver_activity();
        let task = tokio::spawn(async move {
            let _activity = activity;
            // The runtime-owned task holds both execution and compatibility
            // projection. Dropping a request future cannot strand the legacy
            // summary after its durable graph has already finished.
            let _lock_guard =
                WorkflowLockGuard::acquire(runner.locks.clone(), definition.id.clone())?;
            runner.run_workflow_locked(&definition).await
        });
        task.await
            .map_err(|error| anyhow::anyhow!("workflow driver task failed: {error}"))?
    }

    pub async fn wait_for_idle_drivers(&self) {
        loop {
            let notified = self.drivers_idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_drivers.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    pub fn active_driver_count(&self) -> usize {
        self.active_drivers.load(Ordering::Acquire)
    }

    pub fn driver_activity(&self) -> WorkflowDriverActivity {
        self.active_drivers.fetch_add(1, Ordering::AcqRel);
        WorkflowDriverActivity {
            active: self.active_drivers.clone(),
            idle: self.drivers_idle.clone(),
        }
    }

    async fn run_workflow_locked(
        &self,
        definition: &WorkflowDefinition,
    ) -> anyhow::Result<WorkflowRunSummary> {
        let run_id = uuid::Uuid::new_v4().to_string();
        let started_at_ts = chrono::Utc::now().timestamp_millis();
        insert_workflow_run(self.store.as_ref(), &run_id, definition, started_at_ts).await?;

        let graph = match compile_workflow_definition(definition) {
            Ok(graph) => graph,
            Err(error) => {
                let summary = failed_workflow_summary(
                    &run_id,
                    &definition.id,
                    started_at_ts,
                    error.to_string(),
                );
                persist_workflow_run_summary(
                    self.store.as_ref(),
                    self.graph_engine.store(),
                    &summary,
                )
                .await?;
                return Err(error);
            }
        };
        let request = GraphRunRequest {
            context: Default::default(),
            run_id: Some(run_id.clone()),
            thread_id: format!("workflow:{}", definition.id),
            parent_run_id: None,
            parent_execution_id: None,
            candidate_test: None,
            template: None,
            graph,
            inputs: workflow_graph_inputs(definition),
        };

        let graph_result = self.graph_engine.run(request).await;
        let engine_error = graph_result.as_ref().err().map(ToString::to_string);
        let graph_run = match graph_result {
            Ok(run) => run,
            Err(error) => match self.graph_engine.store().get_run(&run_id)? {
                Some(stored) => stored.value,
                None => {
                    let summary = failed_workflow_summary(
                        &run_id,
                        &definition.id,
                        started_at_ts,
                        error.to_string(),
                    );
                    persist_workflow_run_summary(
                        self.store.as_ref(),
                        self.graph_engine.store(),
                        &summary,
                    )
                    .await?;
                    return Err(error);
                }
            },
        };
        let executions = self
            .graph_engine
            .store()
            .list_node_executions(&run_id)?
            .into_iter()
            .map(|stored| stored.value)
            .collect::<Vec<_>>();
        let projection = project_graph_run(
            definition,
            started_at_ts,
            &graph_run,
            &executions,
            engine_error.as_deref(),
        );

        for step in &projection.steps {
            persist_workflow_step(WorkflowStepRunRecord {
                store: self.store.as_ref(),
                run_id: &run_id,
                definition,
                step: &definition.steps[step.step_index],
                idx: step.step_index,
                status: &step.status,
                started_at_ts: step.started_at_ts,
                completed_at_ts: step.completed_at_ts,
                output: step.output.as_ref(),
                error: step.error.as_deref(),
            })
            .await?;
        }
        if projection.summary.status == "completed" {
            persist_datasource_cursors(self.store.as_ref(), definition, &run_id).await?;
        }
        persist_workflow_run_summary(
            self.store.as_ref(),
            self.graph_engine.store(),
            &projection.summary,
        )
        .await?;
        if projection.summary.status == "failed" {
            anyhow::bail!(
                "{}",
                projection
                    .summary
                    .error
                    .as_deref()
                    .unwrap_or("workflow graph failed")
            );
        }
        if let Some(error) = engine_error {
            anyhow::bail!("{error}");
        }

        Ok(projection.summary)
    }
}

fn rhai_compatibility_graph(name: &str, script: &str) -> GraphDefinition {
    let limits = GraphLimits {
        max_replans: 0,
        ..GraphLimits::default()
    };
    GraphDefinition {
        schema_version: GRAPH_SCHEMA_VERSION,
        graph_id: format!("rhai:{name}"),
        entry_node_id: "rhai".to_string(),
        terminal_node_ids: vec!["rhai".to_string()],
        nodes: vec![GraphNode {
            node_id: "rhai".to_string(),
            kind: NodeKind::OpaqueLegacy {
                adapter: "rhai".to_string(),
                config: json!({
                    "name": name,
                    "script": script,
                }),
            },
            effect_class: EffectClass::NonIdempotentWrite,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: GraphRetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        }],
        edges: Vec::new(),
        limits,
    }
}

struct WorkflowProjection {
    summary: WorkflowRunSummary,
    steps: Vec<ProjectedWorkflowStep>,
}

struct ProjectedWorkflowStep {
    step_index: usize,
    status: String,
    started_at_ts: i64,
    completed_at_ts: Option<i64>,
    output: Option<Value>,
    error: Option<String>,
}

fn workflow_graph_inputs(definition: &WorkflowDefinition) -> Value {
    json!({
        "workflow": {
            "id": definition.id,
            "enabled": definition.enabled,
            "schedule": definition.schedule,
            "sourcePath": definition.source_path,
        },
        "trigger": definition.trigger,
        "datasources": definition.datasources,
    })
}

fn project_graph_run(
    definition: &WorkflowDefinition,
    legacy_started_at_ts: i64,
    graph_run: &GraphRun,
    executions: &[NodeExecution],
    engine_error: Option<&str>,
) -> WorkflowProjection {
    let mut latest_by_node = HashMap::<&str, &NodeExecution>::new();
    for execution in executions {
        latest_by_node
            .entry(execution.node_id.as_str())
            .and_modify(|current| {
                if (
                    execution.plan_revision,
                    execution.attempt,
                    execution.started_at_ts,
                ) > (
                    current.plan_revision,
                    current.attempt,
                    current.started_at_ts,
                ) {
                    *current = execution;
                }
            })
            .or_insert(execution);
    }

    let mut steps = Vec::new();
    let mut outputs = Vec::new();
    for (step_index, step) in definition.steps.iter().enumerate() {
        let step_id = step.id(step_index);
        let Some(execution) = latest_by_node.get(step_id.as_str()).copied() else {
            continue;
        };
        let status = node_execution_status(execution.status).to_string();
        if execution.status == NodeExecutionStatus::Succeeded {
            outputs.push(json!({
                "stepId": step_id,
                "kind": step.kind(),
                "output": execution.output,
            }));
        }
        steps.push(ProjectedWorkflowStep {
            step_index,
            status,
            started_at_ts: graph_timestamp(execution.started_at_ts),
            completed_at_ts: execution.completed_at_ts.map(graph_timestamp),
            output: execution.output.clone(),
            error: execution.error.clone(),
        });
    }

    // Compatibility projection must never clear the duplicate-run gate while
    // durable graph truth is still active. A driver error is diagnostic; it
    // does not make a Planned/Running/Replanning graph terminal.
    let status = graph_run_status(graph_run.status);
    let error = if status == "completed" {
        None
    } else {
        graph_run
            .error
            .clone()
            .or_else(|| engine_error.map(str::to_string))
            .or_else(|| {
                graph_run.suspension.as_ref().map(|suspension| {
                    format!(
                        "workflow graph stopped at node '{}' ({:?})",
                        suspension.node_id, suspension.reason
                    )
                })
            })
            .or_else(|| Some(format!("workflow graph stopped with status {status}")))
    };
    let completed_at_ts = graph_run
        .completed_at_ts
        .map(graph_timestamp)
        .or_else(|| (status == "failed").then(|| chrono::Utc::now().timestamp_millis()));

    WorkflowProjection {
        summary: WorkflowRunSummary {
            run_id: graph_run.run_id.clone(),
            workflow_id: definition.id.clone(),
            status: status.to_string(),
            started_at_ts: legacy_started_at_ts,
            completed_at_ts,
            output: Some(json!({ "steps": outputs })),
            error,
        },
        steps,
    }
}

fn graph_run_status(status: GraphRunStatus) -> &'static str {
    match status {
        GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning => "running",
        GraphRunStatus::Suspended => "suspended",
        GraphRunStatus::Completed => "completed",
        GraphRunStatus::Failed => "failed",
        GraphRunStatus::Cancelled => "cancelled",
        GraphRunStatus::EffectUnknown => "effectUnknown",
    }
}

fn node_execution_status(status: NodeExecutionStatus) -> &'static str {
    match status {
        NodeExecutionStatus::Ready | NodeExecutionStatus::Running => "running",
        NodeExecutionStatus::Succeeded => "completed",
        NodeExecutionStatus::Failed => "failed",
        NodeExecutionStatus::Skipped => "skipped",
        NodeExecutionStatus::Suspended => "suspended",
        NodeExecutionStatus::Interrupted => "interrupted",
        NodeExecutionStatus::EffectUnknown => "effectUnknown",
    }
}

fn graph_timestamp(timestamp: u64) -> i64 {
    i64::try_from(timestamp).unwrap_or(i64::MAX)
}

fn failed_workflow_summary(
    run_id: &str,
    workflow_id: &str,
    started_at_ts: i64,
    error: String,
) -> WorkflowRunSummary {
    WorkflowRunSummary {
        run_id: run_id.to_string(),
        workflow_id: workflow_id.to_string(),
        status: "failed".to_string(),
        started_at_ts,
        completed_at_ts: Some(chrono::Utc::now().timestamp_millis()),
        output: Some(json!({ "steps": [] })),
        error: Some(error),
    }
}

fn orphaned_workflow_summary(mut summary: WorkflowRunSummary, error: String) -> WorkflowRunSummary {
    summary.status = "failed".to_string();
    summary.completed_at_ts = Some(chrono::Utc::now().timestamp_millis());
    summary.error = Some(error);
    summary
}

fn load_workflows(paths: &[String]) -> WorkflowLoadReport {
    let mut report = WorkflowLoadReport::default();
    for path in paths {
        let path = PathBuf::from(path);
        if path.is_dir() {
            load_workflow_dir(&path, &mut report);
        } else if path.exists() {
            load_workflow_file(&path, &mut report);
        }
    }
    report
}

fn load_workflow_dir(path: &Path, report: &mut WorkflowLoadReport) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if matches!(ext, "json" | "yaml" | "yml") {
            load_workflow_file(&path, report);
        }
    }
}

fn load_workflow_file(path: &Path, report: &mut WorkflowLoadReport) {
    let source = path.to_string_lossy().to_string();
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) => {
            report.diagnostics.push(format!("{source}: {error}"));
            return;
        }
    };

    let parsed = match path.extension().and_then(|ext| ext.to_str()) {
        Some("yaml") | Some("yml") => {
            serde_yaml::from_str::<WorkflowDefinition>(&raw).map_err(|error| error.to_string())
        }
        _ => serde_json::from_str::<WorkflowDefinition>(&raw).map_err(|error| error.to_string()),
    };

    match parsed {
        Ok(mut definition) => {
            definition.source_path = Some(source);
            report.definitions.push(definition);
        }
        Err(error) => report.diagnostics.push(format!("{source}: {error}")),
    }
}

async fn persist_workflow_definition(
    store: &RuntimeStore,
    definition: &WorkflowDefinition,
) -> anyhow::Result<()> {
    store.put_state(NS_WORKFLOWS, definition.id.as_bytes(), definition)
}

async fn insert_workflow_run(
    store: &RuntimeStore,
    run_id: &str,
    definition: &WorkflowDefinition,
    started_at_ts: i64,
) -> anyhow::Result<()> {
    // Index first: if the process stops before the summary is durable, the
    // unresolved marker conservatively blocks another run until startup
    // repair removes the orphaned index entry.
    index_workflow_run_start(store, run_id, &definition.id, started_at_ts)?;
    store.put_state(NS_WORKFLOW_RUN_DEFINITIONS, run_id.as_bytes(), definition)?;
    store.put_state(
        NS_WORKFLOW_RUNS,
        run_id.as_bytes(),
        &WorkflowRunSummary {
            run_id: run_id.to_string(),
            workflow_id: definition.id.clone(),
            status: "running".to_string(),
            started_at_ts,
            completed_at_ts: None,
            output: None,
            error: None,
        },
    )
}

async fn persist_workflow_run_summary(
    store: &RuntimeStore,
    graph_store: &plugin_graph::GraphStore,
    summary: &WorkflowRunSummary,
) -> anyhow::Result<()> {
    // Summary first: a crash before the activity-index update leaves a stale
    // unresolved marker, which fails closed and is repaired at next startup.
    store.put_state(NS_WORKFLOW_RUNS, summary.run_id.as_bytes(), summary)?;
    sync_workflow_activity_index(store, graph_store, summary)
}

struct WorkflowStepRunRecord<'a> {
    store: &'a RuntimeStore,
    run_id: &'a str,
    definition: &'a WorkflowDefinition,
    step: &'a WorkflowStep,
    idx: usize,
    status: &'a str,
    started_at_ts: i64,
    completed_at_ts: Option<i64>,
    output: Option<&'a Value>,
    error: Option<&'a str>,
}

async fn persist_workflow_step(record: WorkflowStepRunRecord<'_>) -> anyhow::Result<()> {
    let key = format!("{}:{}", record.run_id, record.idx);
    record.store.put_state(
        NS_WORKFLOW_STEPS,
        key.as_bytes(),
        &json!({
            "stepRunId": key,
            "runId": record.run_id,
            "workflowId": record.definition.id,
            "stepId": record.step.id(record.idx),
            "stepIndex": record.idx,
            "stepKind": record.step.kind(),
            "status": record.status,
            "startedAtTs": record.started_at_ts,
            "completedAtTs": record.completed_at_ts,
            "output": record.output,
            "error": record.error,
        }),
    )
}

async fn persist_datasource_cursors(
    store: &RuntimeStore,
    definition: &WorkflowDefinition,
    run_id: &str,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp_millis();
    for datasource in &definition.datasources {
        let key = format!("{}\0{}", definition.id, datasource.id);
        store.put_state(
            NS_DATASOURCE_CURSORS,
            key.as_bytes(),
            &json!({ "lastRunId": run_id, "lastRunAtTs": now }),
        )?;
    }
    Ok(())
}

fn repair_workflow_run_indexes(
    store: &RuntimeStore,
    graph_store: &plugin_graph::GraphStore,
) -> anyhow::Result<()> {
    let summaries = store.scan_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS)?;
    let mut activities = BTreeMap::<String, WorkflowActivityIndex>::new();
    let mut replacements =
        Vec::<(Vec<u8>, Value)>::with_capacity(summaries.len().saturating_mul(2));

    for summary in summaries {
        let activity = activities
            .entry(summary.workflow_id.clone())
            .or_insert_with(|| WorkflowActivityIndex::new(&summary.workflow_id));
        activity.latest_started_at_ts = Some(
            activity
                .latest_started_at_ts
                .map_or(summary.started_at_ts, |latest| {
                    latest.max(summary.started_at_ts)
                }),
        );
        let graph_unresolved = graph_store
            .get_run(&summary.run_id)?
            .is_some_and(|run| graph_workflow_status_is_unresolved(run.value.status));
        if (workflow_status_is_unresolved(&summary.status) || graph_unresolved)
            && !activity.unresolved_run_ids.contains(&summary.run_id)
        {
            activity.unresolved_run_ids.push(summary.run_id.clone());
        }
        let history = WorkflowHistoryIndexEntry {
            schema_version: WORKFLOW_RUN_INDEX_SCHEMA_VERSION,
            workflow_id: summary.workflow_id.clone(),
            run_id: summary.run_id.clone(),
            started_at_ts: summary.started_at_ts,
        };
        replacements.push((
            workflow_history_key(&summary.workflow_id, summary.started_at_ts, &summary.run_id),
            serde_json::to_value(history)?,
        ));
    }

    for activity in activities.values_mut() {
        activity.unresolved_run_ids.sort();
        replacements.push((
            workflow_activity_key(&activity.workflow_id),
            serde_json::to_value(&*activity)?,
        ));
    }
    store
        .state()
        .replace_prefix(NS_WORKFLOW_RUN_INDEXES, [], replacements)?;
    Ok(())
}

fn index_workflow_run_start(
    store: &RuntimeStore,
    run_id: &str,
    workflow_id: &str,
    started_at_ts: i64,
) -> anyhow::Result<()> {
    let mut activity = workflow_activity_index(store, workflow_id)?
        .unwrap_or_else(|| WorkflowActivityIndex::new(workflow_id));
    activity.latest_started_at_ts = Some(
        activity
            .latest_started_at_ts
            .map_or(started_at_ts, |latest| latest.max(started_at_ts)),
    );
    if !activity
        .unresolved_run_ids
        .iter()
        .any(|existing| existing == run_id)
    {
        activity.unresolved_run_ids.push(run_id.to_string());
        activity.unresolved_run_ids.sort();
    }
    let history = WorkflowHistoryIndexEntry {
        schema_version: WORKFLOW_RUN_INDEX_SCHEMA_VERSION,
        workflow_id: workflow_id.to_string(),
        run_id: run_id.to_string(),
        started_at_ts,
    };
    store.state().apply(
        NS_WORKFLOW_RUN_INDEXES,
        vec![
            StateMutation::Put {
                key: workflow_activity_key(workflow_id),
                value: serde_json::to_value(activity)?,
                expected_revision: None,
            },
            StateMutation::Put {
                key: workflow_history_key(workflow_id, started_at_ts, run_id),
                value: serde_json::to_value(history)?,
                expected_revision: None,
            },
        ],
    )?;
    Ok(())
}

fn sync_workflow_activity_index(
    store: &RuntimeStore,
    graph_store: &plugin_graph::GraphStore,
    summary: &WorkflowRunSummary,
) -> anyhow::Result<()> {
    let mut activity = workflow_activity_index(store, &summary.workflow_id)?
        .unwrap_or_else(|| WorkflowActivityIndex::new(&summary.workflow_id));
    activity.latest_started_at_ts = Some(
        activity
            .latest_started_at_ts
            .map_or(summary.started_at_ts, |latest| {
                latest.max(summary.started_at_ts)
            }),
    );
    let graph_unresolved = graph_store
        .get_run(&summary.run_id)?
        .is_some_and(|run| graph_workflow_status_is_unresolved(run.value.status));
    let unresolved = workflow_status_is_unresolved(&summary.status) || graph_unresolved;
    if unresolved {
        if !activity
            .unresolved_run_ids
            .iter()
            .any(|run_id| run_id == &summary.run_id)
        {
            activity.unresolved_run_ids.push(summary.run_id.clone());
            activity.unresolved_run_ids.sort();
        }
    } else {
        activity
            .unresolved_run_ids
            .retain(|run_id| run_id != &summary.run_id);
    }
    store.put_state(
        NS_WORKFLOW_RUN_INDEXES,
        &workflow_activity_key(&summary.workflow_id),
        &activity,
    )
}

fn workflow_activity_index(
    store: &RuntimeStore,
    workflow_id: &str,
) -> anyhow::Result<Option<WorkflowActivityIndex>> {
    let index = store.get_state::<WorkflowActivityIndex>(
        NS_WORKFLOW_RUN_INDEXES,
        &workflow_activity_key(workflow_id),
    )?;
    if let Some(index) = &index {
        validate_workflow_activity_index(index)?;
        if index.workflow_id != workflow_id {
            anyhow::bail!(
                "workflow activity index key for '{workflow_id}' contains workflow '{}'",
                index.workflow_id
            );
        }
    }
    Ok(index)
}

fn validate_workflow_activity_index(index: &WorkflowActivityIndex) -> anyhow::Result<()> {
    if index.schema_version != WORKFLOW_RUN_INDEX_SCHEMA_VERSION {
        anyhow::bail!(
            "workflow activity index '{}' has unsupported schema version {}",
            index.workflow_id,
            index.schema_version
        );
    }
    Ok(())
}

fn validate_workflow_history_index_entry(
    entry: &WorkflowHistoryIndexEntry,
    workflow_id: &str,
) -> anyhow::Result<()> {
    if entry.schema_version != WORKFLOW_RUN_INDEX_SCHEMA_VERSION {
        anyhow::bail!(
            "workflow history index '{}' has unsupported schema version {}",
            entry.run_id,
            entry.schema_version
        );
    }
    if entry.workflow_id != workflow_id {
        anyhow::bail!(
            "workflow history index for '{workflow_id}' contains workflow '{}'",
            entry.workflow_id
        );
    }
    Ok(())
}

fn workflow_activity_key(workflow_id: &str) -> Vec<u8> {
    format!("activity/{}", encode_workflow_id(workflow_id)).into_bytes()
}

fn workflow_history_prefix(workflow_id: &str) -> Vec<u8> {
    format!("history/{}/", encode_workflow_id(workflow_id)).into_bytes()
}

fn workflow_history_key(workflow_id: &str, started_at_ts: i64, run_id: &str) -> Vec<u8> {
    let signed_order = (started_at_ts as u64) ^ (1_u64 << 63);
    let reverse_order = u64::MAX - signed_order;
    format!(
        "history/{}/{reverse_order:020}/{run_id}",
        encode_workflow_id(workflow_id)
    )
    .into_bytes()
}

fn encode_workflow_id(workflow_id: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(workflow_id.len().saturating_mul(2));
    for byte in workflow_id.bytes() {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

async fn last_workflow_run_started(
    store: &RuntimeStore,
    workflow_id: &str,
) -> anyhow::Result<Option<i64>> {
    Ok(workflow_activity_index(store, workflow_id)?.and_then(|index| index.latest_started_at_ts))
}

fn unresolved_workflow_ids(
    store: &RuntimeStore,
    graph_store: &plugin_graph::GraphStore,
) -> anyhow::Result<HashSet<String>> {
    let mut unresolved = HashSet::new();
    for index in
        store.scan_state_prefix::<WorkflowActivityIndex>(NS_WORKFLOW_RUN_INDEXES, b"activity/")?
    {
        validate_workflow_activity_index(&index)?;
        if workflow_activity_has_unresolved_run(store, graph_store, &index)? {
            unresolved.insert(index.workflow_id);
        }
    }
    Ok(unresolved)
}

fn workflow_has_unresolved_run(
    store: &RuntimeStore,
    graph_store: &plugin_graph::GraphStore,
    workflow_id: &str,
) -> anyhow::Result<bool> {
    let Some(index) = workflow_activity_index(store, workflow_id)? else {
        return Ok(false);
    };
    workflow_activity_has_unresolved_run(store, graph_store, &index)
}

fn workflow_activity_has_unresolved_run(
    store: &RuntimeStore,
    graph_store: &plugin_graph::GraphStore,
    index: &WorkflowActivityIndex,
) -> anyhow::Result<bool> {
    for run_id in &index.unresolved_run_ids {
        let summary = store.get_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS, run_id.as_bytes())?;
        let graph_run = graph_store.get_run(run_id)?;
        // Missing summary means the start index may have reached durable
        // storage before its cross-namespace run record. Fail closed until
        // startup repair can prove that the marker is orphaned.
        if summary.is_none()
            || summary
                .as_ref()
                .is_some_and(|summary| workflow_status_is_unresolved(&summary.status))
            || graph_run
                .as_ref()
                .is_some_and(|run| graph_workflow_status_is_unresolved(run.value.status))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn workflow_status_is_unresolved(status: &str) -> bool {
    matches!(status, "running" | "suspended" | "effectUnknown")
}

fn graph_workflow_status_is_unresolved(status: GraphRunStatus) -> bool {
    matches!(
        status,
        GraphRunStatus::Planned
            | GraphRunStatus::Running
            | GraphRunStatus::Suspended
            | GraphRunStatus::Replanning
            | GraphRunStatus::EffectUnknown
    )
}

async fn list_workflow_runs(
    store: &RuntimeStore,
    workflow_id: &str,
    limit: usize,
) -> anyhow::Result<Vec<WorkflowRunSummary>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let entries = store.scan_state_prefix_limit::<WorkflowHistoryIndexEntry>(
        NS_WORKFLOW_RUN_INDEXES,
        workflow_history_prefix(workflow_id),
        limit,
    )?;
    let mut runs = Vec::with_capacity(entries.len());
    for entry in entries {
        validate_workflow_history_index_entry(&entry, workflow_id)?;
        let summary = store
            .get_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS, entry.run_id.as_bytes())?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "workflow history index for '{}' references missing run '{}'; restart to \
                     repair workflow indexes",
                    workflow_id,
                    entry.run_id
                )
            })?;
        runs.push(summary);
    }
    Ok(runs)
}

fn default_enabled() -> bool {
    true
}

fn default_max_attempts() -> u32 {
    1
}

/// RAII guard for workflow execution locks. Acquires the lock in `acquire`
/// and releases it on `Drop`, ensuring the lock is always freed even if the
/// surrounding future is cancelled or panics.
///
/// Uses `std::sync::Mutex` (not tokio) so the lock can be released
/// synchronously in `Drop` — avoiding a race condition where a deferred
/// `tokio::spawn` removal task runs *after* a new `acquire()` for the same
/// ID, causing a false "already running" rejection. The lock is held only
/// briefly for HashSet insert/remove, so a std Mutex is appropriate.
pub struct WorkflowDriverActivity {
    active: Arc<AtomicUsize>,
    idle: Arc<Notify>,
}

impl Drop for WorkflowDriverActivity {
    fn drop(&mut self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle.notify_waiters();
        }
    }
}

pub struct WorkflowLockGuard {
    locks: Arc<std::sync::Mutex<HashSet<String>>>,
    id: String,
}

impl WorkflowLockGuard {
    fn acquire(locks: Arc<std::sync::Mutex<HashSet<String>>>, id: String) -> anyhow::Result<Self> {
        {
            let mut set = locks.lock().unwrap_or_else(|e| e.into_inner());
            if !set.insert(id.clone()) {
                anyhow::bail!("workflow {id} is already running");
            }
        }
        Ok(Self { locks, id })
    }
}

impl Drop for WorkflowLockGuard {
    fn drop(&mut self) {
        let mut set = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::HashMap;

    use miumiu_contracts::llm::LlmConfig;
    use mmdb::native_memory::MemoryDatabase;
    use plugin_graph::executor::{
        GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
    };
    use plugin_graph::model::{EffectClass, GRAPH_SCHEMA_VERSION};
    use plugin_graph::store::GraphStore;
    use plugin_llm::registry::Registry;

    #[test]
    fn parses_json_workflow_definition() {
        let raw = r#"{
            "id": "daily",
            "enabled": true,
            "schedule": { "intervalSeconds": 60 },
            "steps": [
                { "kind": "memorySearch", "id": "search", "query": "rust", "limit": 3 }
            ]
        }"#;
        let definition: WorkflowDefinition = serde_json::from_str(raw).unwrap();
        assert_eq!(definition.id, "daily");
        assert_eq!(definition.steps[0].kind(), "memorySearch");
    }

    #[test]
    fn declarative_memory_recall_rejects_limits_above_runtime_capability() {
        let error = serde_json::from_str::<WorkflowDefinition>(
            r#"{
                "id": "unbounded-recall",
                "steps": [{"kind": "memorySearch", "query": "rust", "limit": 26}]
            }"#,
        )
        .unwrap_err();

        assert!(error.to_string().contains("must not exceed 25"));

        let error = serde_json::from_str::<WorkflowDefinition>(
            r#"{
                "id": "empty-recall",
                "steps": [{"kind": "memorySearch", "query": "rust", "limit": 0}]
            }"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("must be positive"));
    }

    #[test]
    fn declarative_write_memory_is_not_admitted() {
        let error = serde_json::from_str::<WorkflowDefinition>(
            r#"{
                "id": "retired-write",
                "steps": [{"kind": "writeMemory", "content": "remember this"}]
            }"#,
        )
        .unwrap_err();

        assert!(error.to_string().contains("unknown variant `writeMemory`"));
    }

    #[test]
    fn graph_inputs_preserve_trigger_and_datasource_context() {
        let definition: WorkflowDefinition = serde_json::from_str(
            r#"{
                "id": "contextual",
                "trigger": {"kind": "timer"},
                "datasources": [{"id": "feed", "url": "https://example.com"}],
                "steps": [{ "kind": "memorySearch", "query": "rust" }]
            }"#,
        )
        .unwrap();
        let inputs = workflow_graph_inputs(&definition);
        assert_eq!(inputs["workflow"]["id"], "contextual");
        assert_eq!(inputs["trigger"]["kind"], "timer");
        assert_eq!(inputs["datasources"][0]["id"], "feed");
    }

    #[test]
    fn durable_graph_statuses_that_require_operator_or_driver_progress_block_rhai_reruns() {
        for status in [
            GraphRunStatus::Planned,
            GraphRunStatus::Running,
            GraphRunStatus::Suspended,
            GraphRunStatus::Replanning,
            GraphRunStatus::EffectUnknown,
        ] {
            assert!(
                graph_workflow_status_is_unresolved(status),
                "{status:?} should block a Rhai rerun"
            );
        }
        for status in [
            GraphRunStatus::Completed,
            GraphRunStatus::Failed,
            GraphRunStatus::Cancelled,
        ] {
            assert!(
                !graph_workflow_status_is_unresolved(status),
                "{status:?} should not block a Rhai rerun"
            );
        }
    }

    #[test]
    fn projects_graph_attempts_into_the_legacy_summary_shape() {
        let definition: WorkflowDefinition = serde_json::from_str(
            r#"{
                "id": "projected",
                "steps": [
                    {"kind": "memorySearch", "id": "search", "query": "rust"},
                    {"kind": "httpFetch", "id": "fetch", "url": "https://example.com", "method": "POST"}
                ]
            }"#,
        )
        .unwrap();
        let executions = vec![
            node_execution(
                "run-1",
                "search",
                1,
                NodeExecutionStatus::Succeeded,
                Some(json!(["record"])),
                None,
            ),
            node_execution(
                "run-1",
                "fetch",
                1,
                NodeExecutionStatus::EffectUnknown,
                None,
                Some("connection dropped".to_string()),
            ),
        ];
        let run = graph_run(
            "run-1",
            GraphRunStatus::EffectUnknown,
            Some("connection dropped".to_string()),
        );

        let projection = project_graph_run(&definition, 900, &run, &executions, None);

        assert_eq!(projection.summary.status, "effectUnknown");
        assert_eq!(projection.summary.started_at_ts, 900);
        assert_eq!(projection.summary.completed_at_ts, None);
        assert_eq!(
            projection.summary.output,
            Some(json!({
                "steps": [{
                    "stepId": "search",
                    "kind": "memorySearch",
                    "output": ["record"],
                }]
            }))
        );
        assert_eq!(projection.steps.len(), 2);
        assert_eq!(projection.steps[0].status, "completed");
        assert_eq!(projection.steps[1].status, "effectUnknown");
        assert_eq!(
            projection.steps[1].error.as_deref(),
            Some("connection dropped")
        );
    }

    #[test]
    fn an_engine_error_keeps_active_graph_projection_unresolved() {
        let definition: WorkflowDefinition = serde_json::from_str(
            r#"{
                "id": "interrupted",
                "steps": [{"kind": "memorySearch", "id": "search", "query": "rust"}]
            }"#,
        )
        .unwrap();
        let run = graph_run("run-2", GraphRunStatus::Running, None);

        let projection = project_graph_run(&definition, 100, &run, &[], Some("checkpoint failed"));

        assert_eq!(projection.summary.status, "running");
        assert_eq!(
            projection.summary.error.as_deref(),
            Some("checkpoint failed")
        );
        assert_eq!(projection.summary.completed_at_ts, None);
    }

    #[tokio::test]
    async fn repaired_indexes_bound_steady_state_lookups_after_thousands_of_runs() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(temp.path().join("store")).unwrap());
        let graph_store = GraphStore::new(store.clone());
        let mut mutations = Vec::new();
        for index in 0..2_000_i64 {
            let summary = WorkflowRunSummary {
                run_id: format!("history-{index:04}"),
                workflow_id: "indexed".to_string(),
                status: "completed".to_string(),
                started_at_ts: index,
                completed_at_ts: Some(index + 1),
                output: None,
                error: None,
            };
            mutations.push(StateMutation::Put {
                key: summary.run_id.as_bytes().to_vec(),
                value: serde_json::to_value(summary).unwrap(),
                expected_revision: None,
            });
        }
        let blocked = WorkflowRunSummary {
            run_id: "blocked-run".to_string(),
            workflow_id: "blocked".to_string(),
            status: "suspended".to_string(),
            started_at_ts: 7,
            completed_at_ts: None,
            output: None,
            error: None,
        };
        mutations.push(StateMutation::Put {
            key: blocked.run_id.as_bytes().to_vec(),
            value: serde_json::to_value(blocked).unwrap(),
            expected_revision: None,
        });
        store.state().apply(NS_WORKFLOW_RUNS, mutations).unwrap();

        repair_workflow_run_indexes(store.as_ref(), &graph_store).unwrap();

        // Poison the sixth-newest raw summary after repair. Any old
        // scan-all-history implementation would decode this record and fail,
        // while the bounded history index only resolves the requested five.
        store
            .put_state(
                NS_WORKFLOW_RUNS,
                b"history-1994",
                &json!({"malformed": true}),
            )
            .unwrap();

        assert_eq!(
            last_workflow_run_started(store.as_ref(), "indexed")
                .await
                .unwrap(),
            Some(1_999)
        );
        assert!(!workflow_has_unresolved_run(store.as_ref(), &graph_store, "indexed").unwrap());
        assert!(workflow_has_unresolved_run(store.as_ref(), &graph_store, "blocked").unwrap());
        assert_eq!(
            unresolved_workflow_ids(store.as_ref(), &graph_store).unwrap(),
            HashSet::from(["blocked".to_string()])
        );

        let listed = list_workflow_runs(store.as_ref(), "indexed", 5)
            .await
            .unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|summary| summary.started_at_ts)
                .collect::<Vec<_>>(),
            [1_999, 1_998, 1_997, 1_996, 1_995]
        );
    }

    #[test]
    fn workflow_index_keys_isolate_arbitrary_workflow_ids() {
        assert_ne!(workflow_activity_key("a/b"), workflow_activity_key("a"));
        assert_ne!(workflow_history_prefix("a/b"), workflow_history_prefix("a"));
        assert!(workflow_history_key("a/b", 1, "run").starts_with(&workflow_history_prefix("a/b")));
        assert!(!workflow_history_key("a/b", 1, "run").starts_with(&workflow_history_prefix("a")));
    }

    #[tokio::test]
    async fn declarative_run_uses_graph_engine_and_advances_cursor_on_completion() {
        let (_temp, store, runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });

        let summary = runner.run_workflow_locked(&definition).await.unwrap();

        assert_eq!(summary.status, "completed");
        assert_eq!(
            summary.output,
            Some(json!({
                "steps": [{
                    "stepId": "search",
                    "kind": "memorySearch",
                    "output": {"nodeId": "search"},
                }]
            }))
        );
        let persisted = list_workflow_runs(store.as_ref(), "compat", 10)
            .await
            .unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].run_id, summary.run_id);
        assert_eq!(persisted[0].status, summary.status);
        assert_eq!(persisted[0].output, summary.output);
        let cursor: Option<Value> = store
            .get_state(NS_DATASOURCE_CURSORS, b"compat\0feed")
            .unwrap();
        assert_eq!(cursor.unwrap()["lastRunId"], persisted[0].run_id);
    }

    #[tokio::test]
    async fn effect_unknown_is_durable_and_does_not_advance_cursor() {
        let (_temp, store, runner) = test_runner(FakeExecutorMode::EffectUnknown).await;
        let definition = workflow_with_datasource(WorkflowStep::HttpFetch {
            id: Some("write".to_string()),
            url: "https://example.com".to_string(),
            method: "POST".to_string(),
            body: Some(json!({"remember": true})),
        });

        let summary = runner.run_workflow_locked(&definition).await.unwrap();

        assert_eq!(summary.status, "effectUnknown");
        assert!(summary
            .error
            .as_deref()
            .unwrap()
            .contains("uncertain write"));
        assert_eq!(summary.completed_at_ts, None);
        let persisted = list_workflow_runs(store.as_ref(), "compat", 10)
            .await
            .unwrap();
        assert_eq!(persisted[0].run_id, summary.run_id);
        assert_eq!(persisted[0].status, summary.status);
        assert_eq!(persisted[0].error, summary.error);
        let cursor: Option<Value> = store
            .get_state(NS_DATASOURCE_CURSORS, b"compat\0feed")
            .unwrap();
        assert!(cursor.is_none());
    }

    #[tokio::test]
    async fn effect_unknown_rhai_graph_blocks_a_second_manual_run() {
        let (_temp, _store, runner) = test_runner(FakeExecutorMode::EffectUnknown).await;

        let first_error = runner.run_rhai_inline("42").await.unwrap_err();
        assert!(first_error.to_string().contains("EffectUnknown"));

        let second_error = runner.run_rhai_inline("42").await.unwrap_err();
        let message = second_error.to_string();
        assert!(message.contains("unresolved durable graph run"));
        assert!(message.contains("EffectUnknown"));

        let runs = runner.graph_engine.store().list_runs(usize::MAX).unwrap();
        assert_eq!(runs.len(), 1, "the blocked rerun must not create a graph");
    }

    #[tokio::test]
    async fn suspended_rhai_graph_blocks_a_scheduled_or_manual_rerun() {
        let (_temp, _store, runner) = test_runner(FakeExecutorMode::Succeed).await;
        let name = "paused";
        let created = runner
            .graph_engine
            .create_run(GraphRunRequest::new(
                format!("workflow:rhai:{name}"),
                rhai_compatibility_graph(name, "42"),
                json!({"name": name}),
            ))
            .await
            .unwrap();
        runner
            .graph_engine
            .suspend(&created.run_id, json!({"reason": "test"}))
            .await
            .unwrap();

        let error = runner.run_rhai_graph("42", name).await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("unresolved durable graph run"));
        assert!(message.contains("Suspended"));
        assert_eq!(
            runner
                .graph_engine
                .store()
                .list_runs(usize::MAX)
                .unwrap()
                .len(),
            1
        );

        runner.graph_engine.cancel(&created.run_id).await.unwrap();
    }

    #[tokio::test]
    async fn running_rhai_graph_blocks_rerun_after_request_cancellation() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let executor = Arc::new(BlockingGraphExecutor {
            started: started.clone(),
            release: release.clone(),
        });
        let (_temp, _store, runner) = test_runner_with_executor(executor).await;

        let first_runner = runner.clone();
        let first = tokio::spawn(async move { first_runner.run_rhai_inline("42").await });
        started.notified().await;
        first.abort();
        let _ = first.await;

        let error = runner.run_rhai_inline("42").await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("unresolved durable graph run"));
        assert!(message.contains("Running"));
        assert_eq!(
            runner
                .graph_engine
                .store()
                .list_runs(usize::MAX)
                .unwrap()
                .len(),
            1,
            "the durable running graph must prevent duplicate effects"
        );

        release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            runner.graph_engine.wait_for_idle_drivers(),
        )
        .await
        .expect("runtime-owned graph driver should finish after release");
    }

    #[tokio::test]
    async fn startup_reconciles_legacy_summary_when_graph_is_already_terminal() {
        let (_temp, store, mut runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });
        runner.definitions = Arc::new(vec![definition.clone()]);
        let run_id = "recovered-run";
        insert_workflow_run(store.as_ref(), run_id, &definition, 500)
            .await
            .unwrap();
        let graph = compile_workflow_definition(&definition).unwrap();
        let graph_run = runner
            .graph_engine
            .run(GraphRunRequest {
                context: Default::default(),
                run_id: Some(run_id.to_string()),
                thread_id: format!("workflow:{}", definition.id),
                parent_run_id: None,
                parent_execution_id: None,
                candidate_test: None,
                template: None,
                graph,
                inputs: workflow_graph_inputs(&definition),
            })
            .await
            .unwrap();
        assert_eq!(graph_run.status, GraphRunStatus::Completed);

        let report = runner.reconcile_startup_runs().await.unwrap();
        assert_eq!(report.reconciled_run_ids, vec![run_id]);
        assert!(report.orphaned_run_ids.is_empty());
        assert!(report.active_run_ids.is_empty());
        assert!(report.diagnostics.is_empty());
        let persisted: WorkflowRunSummary = store
            .get_state(NS_WORKFLOW_RUNS, run_id.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, "completed");
        assert_eq!(
            persisted.output,
            Some(json!({
                "steps": [{
                    "stepId": "search",
                    "kind": "memorySearch",
                    "output": {"nodeId": "search"},
                }]
            }))
        );
        let cursor: Value = store
            .get_state(NS_DATASOURCE_CURSORS, b"compat\0feed")
            .unwrap()
            .unwrap();
        assert_eq!(cursor["lastRunId"], run_id);
    }

    #[tokio::test]
    async fn startup_fails_legacy_summary_whose_graph_is_missing() {
        let (_temp, store, mut runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });
        runner.definitions = Arc::new(vec![definition.clone()]);
        let run_id = "orphaned-run";
        insert_workflow_run(store.as_ref(), run_id, &definition, 500)
            .await
            .unwrap();

        let report = runner.reconcile_startup_runs().await.unwrap();

        assert_eq!(report.orphaned_run_ids, vec![run_id]);
        assert!(report.reconciled_run_ids.is_empty());
        assert!(report.active_run_ids.is_empty());
        assert!(report.diagnostics.is_empty());
        let persisted: WorkflowRunSummary = store
            .get_state(NS_WORKFLOW_RUNS, run_id.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, "failed");
        assert!(persisted.completed_at_ts.is_some());
        assert!(persisted
            .error
            .as_deref()
            .unwrap()
            .contains("no durable graph run"));
    }

    #[tokio::test]
    async fn startup_leaves_active_graph_for_the_recovery_driver() {
        let (_temp, store, mut runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });
        runner.definitions = Arc::new(vec![definition.clone()]);
        let run_id = "active-run";
        insert_workflow_run(store.as_ref(), run_id, &definition, 500)
            .await
            .unwrap();
        let graph = compile_workflow_definition(&definition).unwrap();
        let graph_run = runner
            .graph_engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: Some(run_id.to_string()),
                thread_id: format!("workflow:{}", definition.id),
                parent_run_id: None,
                parent_execution_id: None,
                candidate_test: None,
                template: None,
                graph,
                inputs: workflow_graph_inputs(&definition),
            })
            .await
            .unwrap();
        assert_eq!(graph_run.status, GraphRunStatus::Planned);

        let report = runner.reconcile_startup_runs().await.unwrap();

        assert_eq!(report.active_run_ids, vec![run_id]);
        assert!(report.reconciled_run_ids.is_empty());
        assert!(report.orphaned_run_ids.is_empty());
        let persisted: WorkflowRunSummary = store
            .get_state(NS_WORKFLOW_RUNS, run_id.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, "running");
        assert_eq!(persisted.completed_at_ts, None);
    }

    #[tokio::test]
    async fn graph_operator_projection_guard_uses_workflow_execution_lock() {
        let (_temp, store, runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });
        let run_id = "operator-lock-run";
        insert_workflow_run(store.as_ref(), run_id, &definition, 500)
            .await
            .unwrap();

        let projection_guard = runner
            .acquire_graph_projection_guard(run_id)
            .unwrap()
            .expect("workflow-owned graph should acquire an exclusion guard");
        let blocked = match WorkflowLockGuard::acquire(runner.locks.clone(), definition.id.clone())
        {
            Ok(_) => panic!("workflow execution lock should remain held during projection"),
            Err(error) => error,
        };
        assert!(blocked.to_string().contains("already running"));

        drop(projection_guard);
        WorkflowLockGuard::acquire(runner.locks.clone(), definition.id)
            .expect("projection completion should release workflow exclusion");
        assert!(runner
            .acquire_graph_projection_guard("graph-native-run")
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn driver_error_still_reconciles_operator_workflow_projection() {
        let (_temp, store, runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });
        let run_id = "operator-driver-error";
        insert_workflow_run(store.as_ref(), run_id, &definition, 500)
            .await
            .unwrap();
        let graph = compile_workflow_definition(&definition).unwrap();
        let graph_run = runner
            .graph_engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: Some(run_id.to_string()),
                thread_id: format!("workflow:{}", definition.id),
                parent_run_id: None,
                parent_execution_id: None,
                candidate_test: None,
                template: None,
                graph,
                inputs: workflow_graph_inputs(&definition),
            })
            .await
            .unwrap();
        assert_eq!(graph_run.status, GraphRunStatus::Planned);

        let reconciled = runner
            .reconcile_recovered_graph_run_with_error(run_id, Some("driver checkpoint failed"))
            .await
            .unwrap();

        assert!(reconciled);
        let persisted: WorkflowRunSummary = store
            .get_state(NS_WORKFLOW_RUNS, run_id.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, "running");
        assert_eq!(persisted.completed_at_ts, None);
        assert_eq!(persisted.error.as_deref(), Some("driver checkpoint failed"));
        assert!(workflow_has_unresolved_run(
            store.as_ref(),
            runner.graph_engine.store(),
            &definition.id,
        )
        .unwrap());
    }

    #[tokio::test]
    async fn scheduler_skips_workflow_with_any_unresolved_legacy_run() {
        let (_temp, store, mut runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });
        runner.definitions = Arc::new(vec![definition.clone()]);
        let run_id = "unresolved-run";
        insert_workflow_run(store.as_ref(), run_id, &definition, 0)
            .await
            .unwrap();

        for status in ["running", "suspended", "effectUnknown"] {
            let mut summary: WorkflowRunSummary = store
                .get_state(NS_WORKFLOW_RUNS, run_id.as_bytes())
                .unwrap()
                .unwrap();
            summary.status = status.to_string();
            persist_workflow_run_summary(store.as_ref(), runner.graph_engine.store(), &summary)
                .await
                .unwrap();

            let results = runner.run_due().await;
            assert!(results.is_empty(), "scheduler ran with {status} history");
            let persisted = list_workflow_runs(store.as_ref(), &definition.id, 10)
                .await
                .unwrap();
            assert_eq!(persisted.len(), 1);
            assert_eq!(persisted[0].run_id, run_id);
        }
    }

    #[tokio::test]
    async fn durable_active_graph_blocks_rerun_even_if_legacy_summary_is_terminal() {
        let (_temp, store, mut runner) = test_runner(FakeExecutorMode::Succeed).await;
        let definition = workflow_with_datasource(WorkflowStep::MemorySearch {
            id: Some("search".to_string()),
            query: "rust".to_string(),
            limit: Some(3),
        });
        runner.definitions = Arc::new(vec![definition.clone()]);
        let run_id = "active-with-stale-summary";
        insert_workflow_run(store.as_ref(), run_id, &definition, 0)
            .await
            .unwrap();
        let graph = compile_workflow_definition(&definition).unwrap();
        runner
            .graph_engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: Some(run_id.to_string()),
                thread_id: format!("workflow:{}", definition.id),
                parent_run_id: None,
                parent_execution_id: None,
                candidate_test: None,
                template: None,
                graph,
                inputs: workflow_graph_inputs(&definition),
            })
            .await
            .unwrap();
        let mut summary: WorkflowRunSummary = store
            .get_state(NS_WORKFLOW_RUNS, run_id.as_bytes())
            .unwrap()
            .unwrap();
        summary.status = "failed".to_string();
        summary.completed_at_ts = Some(1);
        persist_workflow_run_summary(store.as_ref(), runner.graph_engine.store(), &summary)
            .await
            .unwrap();

        let recovery = runner.reconcile_startup_runs().await.unwrap();
        assert_eq!(recovery.active_run_ids, vec![run_id]);
        assert!(runner.run_due().await.is_empty());
        assert!(runner
            .run_once(&definition.id)
            .await
            .unwrap_err()
            .to_string()
            .contains("unresolved"));
    }

    #[derive(Clone, Copy)]
    enum FakeExecutorMode {
        Succeed,
        EffectUnknown,
    }

    struct FakeGraphExecutor {
        mode: FakeExecutorMode,
    }

    #[async_trait]
    impl GraphNodeExecutor for FakeGraphExecutor {
        async fn execute(
            &self,
            request: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            match self.mode {
                FakeExecutorMode::Succeed => Ok(NodeExecutionOutput {
                    context_sources: Vec::new(),
                    output: json!({ "nodeId": request.node.node_id }),
                    external_receipt_id: None,
                }),
                FakeExecutorMode::EffectUnknown => Err(NodeExecutionFailure::effect_unknown(
                    "effect_unknown",
                    "uncertain write",
                )),
            }
        }
    }

    struct BlockingGraphExecutor {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl GraphNodeExecutor for BlockingGraphExecutor {
        async fn execute(
            &self,
            request: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(NodeExecutionOutput {
                context_sources: Vec::new(),
                output: json!({ "nodeId": request.node.node_id }),
                external_receipt_id: None,
            })
        }
    }

    async fn test_runner(
        mode: FakeExecutorMode,
    ) -> (tempfile::TempDir, Arc<RuntimeStore>, WorkflowRunner) {
        test_runner_with_executor(Arc::new(FakeGraphExecutor { mode })).await
    }

    async fn test_runner_with_executor(
        executor: Arc<dyn GraphNodeExecutor>,
    ) -> (tempfile::TempDir, Arc<RuntimeStore>, WorkflowRunner) {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(temp.path().join("store")).unwrap());
        let graph_engine = Arc::new(GraphEngine::new(GraphStore::new(store.clone()), executor));
        let registry = Arc::new(ToolRegistry::new());
        let llm_config = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::new(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        let llm_registry = Arc::new(Registry::build(Vec::new(), &llm_config).unwrap());
        let router = Arc::new(LlmRouter::new(llm_registry));
        let memory = plugin_feature_memory::system::AssistantMemory::bootstrap(
            Arc::new(MemoryDatabase::create(temp.path().join("memory")).unwrap()),
            store.shared_state(),
        )
        .runtime;
        let runner = WorkflowRunner::load(
            &[],
            WorkflowRuntimeDependencies {
                store: store.clone(),
                registry,
                router,
                graph_engine,
                memory,
                context: None,
                feature_scope: miumiu_core::FeatureScopeId::GLOBAL,
                feature_snapshot: Arc::new(miumiu_contracts::features::standard_snapshot()),
            },
        )
        .await
        .unwrap();
        (temp, store, runner)
    }

    fn workflow_with_datasource(step: WorkflowStep) -> WorkflowDefinition {
        WorkflowDefinition {
            id: "compat".to_string(),
            enabled: true,
            schedule: Some(WorkflowSchedule {
                interval_seconds: Some(60),
                every: None,
            }),
            trigger: Some(json!({ "kind": "manual" })),
            datasources: vec![WorkflowDatasource {
                id: "feed".to_string(),
                config: json!({ "kind": "test" }),
            }],
            steps: vec![step],
            retry: RetryPolicy::default(),
            timeout: None,
            source_path: None,
        }
    }

    fn graph_run(run_id: &str, status: GraphRunStatus, error: Option<String>) -> GraphRun {
        GraphRun {
            context: Default::default(),
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            thread_id: "workflow:test".to_string(),
            profile_id: "default".to_string(),
            profile_revision: 1,
            feature_digest: miumiu_core::FeatureSnapshot::default().digest,
            tool_snapshot_digest: plugin_graph::engine::tool_snapshot_digest(&[]),
            parent_run_id: None,
            parent_execution_id: None,
            candidate_test: None,
            template: None,
            active_plan_revision: 1,
            status,
            inputs: json!({}),
            state: json!({}),
            state_revision: 0,
            ready_node_ids: Vec::new(),
            running_node_id: None,
            next_event_seq: 1,
            replan_count: 0,
            suspension: None,
            started_at_ts: 1_000,
            updated_at_ts: 1_001,
            completed_at_ts: None,
            error,
        }
    }

    fn node_execution(
        run_id: &str,
        node_id: &str,
        attempt: u32,
        status: NodeExecutionStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> NodeExecution {
        NodeExecution {
            schema_version: GRAPH_SCHEMA_VERSION,
            execution_id: format!("{run_id}:1:{node_id}:{attempt}"),
            run_id: run_id.to_string(),
            plan_revision: 1,
            node_id: node_id.to_string(),
            attempt,
            expansion: None,
            status,
            effect_class: EffectClass::ReadOnly,
            effect_key: None,
            child_run_ids: Vec::new(),
            input: json!({}),
            output,
            input_hash: "input".to_string(),
            output_hash: None,
            state_revision_read: 0,
            state_revision_written: None,
            started_at_ts: 1_000 + u64::from(attempt),
            completed_at_ts: Some(1_100 + u64::from(attempt)),
            error_code: error.as_ref().map(|_| "test".to_string()),
            error,
        }
    }
}

// ---------------------------------------------------------------------------
// Nucleus plugin + service key (migrated from root `src/composition/plugins.rs`
// / `services.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin, ServiceKey};

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Service key under which the loaded [`WorkflowRunner`] is registered.
pub const WORKFLOWS: ServiceKey<WorkflowRunner> = ServiceKey::new("miumiu/workflows");

/// Nucleus plugin loading workflow definitions from disk, wiring them with the
/// durable dependencies, and publishing the [`WorkflowRunner`] under
/// [`WORKFLOWS`].
pub struct WorkflowFeaturePlugin;

#[async_trait::async_trait]
impl Plugin for WorkflowFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.workflow"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_config::CONFIG.name().to_string(),
                plugin_config::PATHS.name().to_string(),
                plugin_store::STORE.name().to_string(),
                plugin_tools::TOOLS.name().to_string(),
                plugin_llm::LLM_ROUTER.name().to_string(),
                plugin_feature_memory::MEMORY.name().to_string(),
                plugin_context::CONTEXT.name().to_string(),
                plugin_graph::GRAPH_RUNTIME.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(plugin_config::CONFIG)?;
        let paths = ctx.service_key(plugin_config::PATHS)?;
        let store = ctx.service_key(plugin_store::STORE)?;
        let tools = ctx.service_key(plugin_tools::TOOLS)?;
        let router = ctx.service_key(plugin_llm::LLM_ROUTER)?;
        let memory = ctx.service_key(plugin_feature_memory::MEMORY)?;
        let graph = ctx.service_key(plugin_graph::GRAPH_RUNTIME)?;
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
                    context: Some(ctx.service_key(plugin_context::CONTEXT)?),
                    feature_scope: miumiu_core::FeatureScopeId::GLOBAL,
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
        ctx.provide_key(WORKFLOWS, runner).await
    }
}
