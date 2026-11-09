use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;

use crate::features::FeatureSnapshot;

use super::binding::{
    build_node_input, evaluate_predicate, record_expanded_node_output, record_node_output,
    resolve_value, stable_effect_key, stable_hash, BindingContext, MaterializedNodeInputTooLarge,
};
use super::executor::{
    GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
};
use super::model::{
    CandidateTestRef, EdgeWhen, EffectClass, EffectReceipt, EffectReceiptStatus,
    ExpansionExecution, GraphDefinition, GraphRun, GraphRunStatus, GraphSuspension,
    GraphSuspensionReason, JoinMode, NodeExecution, NodeExecutionStatus, NodeKind, PlanRevision,
    PlanRevisionReason, RunEvent, RunEventKind, TemplateRef, GRAPH_SCHEMA_VERSION,
};
use super::planner::{
    GraphPlanner, InitialPlanRequest, PlannerObservation, ReplanRequest, ToolContract,
};
use super::runtime_executor::{MAX_NODE_INPUT_BYTES, MAX_NODE_OUTPUT_BYTES};
use super::store::{CasWrite, GraphStore, Stored};
use super::templates::{candidate_content_hash, template_content_hash};
use super::validator::{validate_graph, validate_plan_revision};

mod context_changes;
mod work_recovery;
pub(crate) use work_recovery::{reconcile_work_child, retire_parked_work_child};

const MAX_RUN_INPUT_BYTES: usize = 1024 * 1024;
const MAX_RUN_STATE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct GraphRunRequest {
    pub context: super::model::GraphContextState,
    pub run_id: Option<String>,
    pub thread_id: String,
    pub parent_run_id: Option<String>,
    pub parent_execution_id: Option<String>,
    pub template: Option<TemplateRef>,
    pub candidate_test: Option<CandidateTestRef>,
    pub graph: GraphDefinition,
    pub inputs: Value,
}

impl GraphRunRequest {
    pub fn new(thread_id: impl Into<String>, graph: GraphDefinition, inputs: Value) -> Self {
        Self {
            context: super::model::GraphContextState {
                goal: graph.graph_id.clone(),
                ..Default::default()
            },
            run_id: None,
            thread_id: thread_id.into(),
            parent_run_id: None,
            parent_execution_id: None,
            template: None,
            candidate_test: None,
            graph,
            inputs,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphRecoveryReport {
    pub resumed: usize,
    pub effect_unknown: usize,
    /// Safe runs whose durable frontier was restored and should be driven by
    /// the runtime after startup.
    pub resumable_run_ids: Vec<String>,
    /// Every run whose durable graph state changed or was selected for
    /// continuation. Compatibility projections can reconcile these IDs after
    /// their owning runtime has loaded.
    pub recovered_run_ids: Vec<String>,
}

#[derive(Debug, Clone)]
struct ToolSnapshot {
    digest: String,
    contracts: Vec<ToolContract>,
}

impl ToolSnapshot {
    fn new(contracts: Vec<ToolContract>) -> Self {
        let digest = tool_snapshot_digest(&contracts);
        Self { digest, contracts }
    }
}

impl Default for ToolSnapshot {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EffectResolution {
    Committed {
        output: Value,
        external_receipt_id: Option<String>,
    },
    NotCommitted {
        retry: bool,
    },
}

#[derive(Clone)]
pub struct GraphEngine {
    work: Option<(
        super::model::WorkGraphOwner,
        crate::runtime::execution::ExecutionHandle,
    )>,
    store: GraphStore,
    executor: Arc<dyn GraphNodeExecutor>,
    /// Serializes whole-run drivers without blocking node-level cancellation.
    /// Public drivers are spawned as owned tasks, so dropping an API/CLI/TUI
    /// request cannot strand a durable run in `Running`.
    drive_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    run_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    cancellation: Arc<Mutex<HashMap<String, CancellationToken>>>,
    active_drivers: Arc<AtomicUsize>,
    drivers_idle: Arc<Notify>,
    planner: Option<Arc<dyn GraphPlanner>>,
    tool_snapshot: Arc<RwLock<ToolSnapshot>>,
    feature_snapshot: Arc<RwLock<FeatureSnapshot>>,
    context: Option<Arc<crate::runtime::context::ContextCoordinator>>,
}

impl GraphEngine {
    pub fn new(store: GraphStore, executor: Arc<dyn GraphNodeExecutor>) -> Self {
        Self {
            work: None,
            store,
            executor,
            drive_locks: Arc::new(Mutex::new(HashMap::new())),
            run_locks: Arc::new(Mutex::new(HashMap::new())),
            cancellation: Arc::new(Mutex::new(HashMap::new())),
            active_drivers: Arc::new(AtomicUsize::new(0)),
            drivers_idle: Arc::new(Notify::new()),
            planner: None,
            tool_snapshot: Arc::new(RwLock::new(ToolSnapshot::default())),
            feature_snapshot: Arc::new(RwLock::new(FeatureSnapshot::default())),
            context: None,
        }
    }

    pub(crate) fn with_work(
        mut self,
        owner: super::model::WorkGraphOwner,
        lease: crate::runtime::execution::ExecutionHandle,
    ) -> Self {
        self.work = Some((owner, lease));
        self
    }
    fn check_owner(&self, run: &GraphRun) -> anyhow::Result<()> {
        match (&self.work, &run.work_owner) {
            (None, None) => Ok(()),
            (Some((owner, lease)), Some(found)) if owner == found => {
                lease.validate_run(lease.run())
            }
            _ => anyhow::bail!("work-owned graph requires its owning work driver"),
        }
    }
    pub(crate) fn authorize_graph_control(&self, id: &str) -> anyhow::Result<()> {
        let stored = self
            .store
            .get_run(id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {id}"))?;
        self.check_owner(&stored.value)
    }

    pub fn with_planner(mut self, planner: Arc<dyn GraphPlanner>) -> Self {
        self.planner = Some(planner);
        self
    }

    pub fn with_context(
        mut self,
        context: Arc<crate::runtime::context::ContextCoordinator>,
    ) -> Self {
        self.context = Some(context);
        self
    }

    pub fn with_feature_snapshot(mut self, features: Arc<FeatureSnapshot>) -> Self {
        self.feature_snapshot = Arc::new(RwLock::new(features.as_ref().clone()));
        self
    }

    pub async fn set_tool_contracts(&self, contracts: Vec<ToolContract>) {
        *self.tool_snapshot.write().await = ToolSnapshot::new(contracts);
    }

    pub async fn set_tool_snapshot(&self, _generation: u64, contracts: Vec<ToolContract>) {
        *self.tool_snapshot.write().await = ToolSnapshot::new(contracts);
    }

    async fn capture_tool_snapshot(&self) -> anyhow::Result<ToolSnapshot> {
        match self.executor.current_tool_contracts().await? {
            Some(contracts) => Ok(ToolSnapshot::new(contracts)),
            None => Ok(self.tool_snapshot.read().await.clone()),
        }
    }

    async fn available_tools(&self, snapshot: &ToolSnapshot) -> anyhow::Result<Vec<ToolContract>> {
        let mut tools = snapshot.contracts.clone();
        if let Some(context) = &self.context {
            let (all, available, _) = context.action_availability().await?;
            tools.retain(|tool| !all.contains(&tool.name) || available.contains(&tool.name));
        }
        Ok(tools)
    }

    pub fn store(&self) -> &GraphStore {
        &self.store
    }

    pub async fn create_run(&self, request: GraphRunRequest) -> anyhow::Result<GraphRun> {
        let tool_snapshot = self.capture_tool_snapshot().await?;
        self.create_run_with_tool_snapshot(request, tool_snapshot)
            .await
    }

    async fn create_run_with_tool_snapshot(
        &self,
        mut request: GraphRunRequest,
        tool_snapshot: ToolSnapshot,
    ) -> anyhow::Result<GraphRun> {
        self.validate_template_request(&request)?;
        self.validate_candidate_test_request(&request)?;
        validate_graph(&request.graph)?;
        let encoded_inputs = serde_json::to_vec(&request.inputs)?;
        if encoded_inputs.len() > MAX_RUN_INPUT_BYTES {
            anyhow::bail!(
                "graph run inputs are {} bytes; maximum is {MAX_RUN_INPUT_BYTES}",
                encoded_inputs.len()
            );
        }
        if request.thread_id.trim().is_empty() {
            anyhow::bail!("graph run thread_id must not be empty");
        }

        let run_id = request
            .run_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let parent_cancellation = if let Some(parent_run_id) = request.parent_run_id.as_deref() {
            let cancellation = self.cancellation_token(parent_run_id).await;
            if cancellation.is_cancelled() {
                anyhow::bail!("parent graph run '{parent_run_id}' is being cancelled");
            }
            Some(cancellation)
        } else {
            None
        };
        self.validate_parent_lineage(
            &run_id,
            request.parent_run_id.as_deref(),
            request.parent_execution_id.as_deref(),
            &request.thread_id,
        )?;
        let features = self.feature_snapshot.read().await.clone();
        if request.context.goal.is_empty() {
            request.context.goal = request.graph.graph_id.clone();
        }
        if self.context.is_some() && request.context.references.is_empty() {
            let run_context =
                crate::runtime::run::RunContext::external(&request.thread_id, &run_id, &features);
            let selected = self.planner_context(&run_context, &request.context).await?;
            request.context.references = selected
                .records
                .into_iter()
                .map(|record| record.header.pin)
                .collect();
        }
        let context_run =
            crate::runtime::run::RunContext::external(&request.thread_id, &run_id, &features);
        self.validate_references(&context_run, request.context.references.clone())
            .await?;
        let now = now_u64();
        let graph_value = serde_json::to_value(&request.graph)?;
        let plan = PlanRevision {
            context_refs: request.context.references.clone(),
            constraint_revision: request.context.constraint_revision,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.clone(),
            revision: 1,
            parent_revision: None,
            reason: PlanRevisionReason::Initial,
            graph: request.graph.clone(),
            content_hash: stable_hash(&graph_value)?,
            created_at_ts: now,
        };
        validate_plan_revision(&plan)?;

        let run = GraphRun {
            work_owner: self.work.as_ref().map(|(owner, _)| owner.clone()),
            context: request.context,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.clone(),
            thread_id: request.thread_id,
            profile_id: features.profile_id,
            profile_revision: features.profile_revision,
            feature_digest: features.digest,
            tool_snapshot_digest: tool_snapshot.digest,
            parent_run_id: request.parent_run_id,
            parent_execution_id: request.parent_execution_id,
            template: request.template,
            candidate_test: request.candidate_test,
            active_plan_revision: 1,
            status: GraphRunStatus::Planned,
            inputs: request.inputs,
            state: json!({}),
            state_revision: 0,
            ready_node_ids: vec![request.graph.entry_node_id],
            running_node_id: None,
            next_event_seq: 1,
            replan_count: 0,
            suspension: None,
            started_at_ts: now,
            updated_at_ts: now,
            completed_at_ts: None,
            error: None,
        };
        let event = RunEvent {
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.clone(),
            sequence: 0,
            plan_revision: 1,
            state_revision: 0,
            kind: RunEventKind::RunCreated,
            node_execution_id: None,
            payload: json!({
                "graphId": request.graph.graph_id,
                "template": run.template,
                "candidateTest": run.candidate_test,
            }),
            created_at_ts: now,
        };
        self.check_owner(&run)?;
        let stored = if let Some((_, lease)) = &self.work {
            lease.create_child(&self.store, run, plan, event)?
        } else {
            self.store.create_run(run, plan, event)?
        };
        self.replace_cancellation_token(&run_id).await;
        if parent_cancellation.is_some_and(|cancellation| cancellation.is_cancelled()) {
            let _ = Box::pin(self.cancel(&run_id)).await;
            anyhow::bail!("parent graph was cancelled while child '{run_id}' was being created");
        }
        Ok(stored.value)
    }

    pub fn run(
        &self,
        request: GraphRunRequest,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<GraphRun>> + Send + 'static>> {
        let engine = self.clone();
        let activity = self.driver_activity();
        let driver = tokio::spawn(async move {
            let _activity = activity;
            let run = engine.create_run(request).await?;
            engine.drive_to_completion(&run.run_id).await
        });
        Box::pin(async move {
            driver
                .await
                .map_err(|error| anyhow::anyhow!("graph run task failed: {error}"))?
        })
    }

    pub async fn plan_and_run(
        &self,
        thread_id: impl Into<String>,
        goal: impl Into<String>,
        inputs: Value,
    ) -> anyhow::Result<GraphRun> {
        let features = self.feature_snapshot.read().await.clone();
        let thread_id = thread_id.into();
        let run_context = crate::runtime::run::RunContext::external(
            &thread_id,
            &uuid::Uuid::new_v4().to_string(),
            &features,
        );
        let (request, tool_snapshot) = self
            .prepare_planned_run(run_context, goal.into(), inputs, Vec::new())
            .await?;
        let engine = self.clone();
        let activity = self.driver_activity();
        let driver = tokio::spawn(async move {
            let _activity = activity;
            let run = engine
                .create_run_with_tool_snapshot(request, tool_snapshot)
                .await?;
            engine.drive_to_completion(&run.run_id).await
        });
        driver
            .await
            .map_err(|error| anyhow::anyhow!("graph run task failed: {error}"))?
    }

    /// The work driver owns dispatch. Bind its lease identity, inputs and
    /// authorized references before publishing the initial plan.
    pub(crate) async fn create_planned_work(
        &self,
        goal: String,
        references: Vec<mmdb::context::RecordPin>,
    ) -> anyhow::Result<GraphRun> {
        let (_, lease) = self
            .work
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("work lease required"))?;
        lease.validate_run(lease.run())?;
        let (request, tools) = self
            .prepare_planned_run(lease.run().clone(), goal, json!({}), references)
            .await?;
        self.create_run_with_tool_snapshot(request, tools).await
    }

    async fn prepare_planned_run(
        &self,
        run: crate::runtime::run::RunContext,
        goal: String,
        inputs: Value,
        references: Vec<mmdb::context::RecordPin>,
    ) -> anyhow::Result<(GraphRunRequest, ToolSnapshot)> {
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("dynamic graph planner is not configured"))?;
        let tools = self.capture_tool_snapshot().await?;
        let mut state = super::model::GraphContextState {
            goal,
            references,
            ..Default::default()
        };
        let selected = self.planner_context(&run, &state).await?;
        state.references = selected
            .references
            .iter()
            .cloned()
            .chain(selected.records.iter().map(|r| r.header.pin.clone()))
            .collect();
        let graph = planner
            .plan(InitialPlanRequest {
                run: Some(run.clone()),
                goal: state.goal.clone(),
                context: selected,
                inputs: inputs.clone(),
                available_tools: self.available_tools(&tools).await?,
            })
            .await?;
        let mut request = GraphRunRequest::new(run.thread_id, graph, inputs);
        request.run_id = Some(run.run_id);
        request.context = state;
        Ok((request, tools))
    }

    pub fn run_to_completion(
        &self,
        run_id: &str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<GraphRun>> + Send + 'static>> {
        let engine = self.clone();
        let run_id = run_id.to_string();
        let activity = self.driver_activity();
        let driver = tokio::spawn(async move {
            let _activity = activity;
            engine.drive_to_completion(&run_id).await
        });
        Box::pin(async move {
            driver
                .await
                .map_err(|error| anyhow::anyhow!("graph driver task failed: {error}"))?
        })
    }

    pub(crate) async fn drive_work(&self, id: &str) -> anyhow::Result<GraphRun> {
        anyhow::ensure!(self.work.is_some(), "work lease required");
        self.drive_to_completion(id).await
    }
    async fn drive_to_completion(&self, run_id: &str) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let drive_lock = self.drive_lock(run_id).await;
        let _driver = drive_lock.lock().await;
        loop {
            let current = self
                .store
                .get_run(run_id)?
                .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?
                .value;
            if let Some(suspended) = self.suspend_for_snapshot_mismatch(&current).await? {
                return Ok(suspended);
            }
            if !matches!(
                current.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning
            ) {
                if is_terminal(current.status) {
                    self.release_run_handles(run_id).await;
                }
                return Ok(current);
            }
            // Replanning is an in-flight planner state, not an executable
            // frontier. Startup recovery converts any orphaned instance to a
            // durable failure instead of spinning.
            if current.status == GraphRunStatus::Replanning {
                return Ok(current);
            }
            self.step(run_id).await?;
        }
    }

    async fn suspend_for_snapshot_mismatch(
        &self,
        current: &GraphRun,
    ) -> anyhow::Result<Option<GraphRun>> {
        if !matches!(
            current.status,
            GraphRunStatus::Planned | GraphRunStatus::Running
        ) || current.running_node_id.is_some()
        {
            return Ok(None);
        }
        let active_feature_digest = self.feature_snapshot.read().await.digest.clone();
        if current.feature_digest != active_feature_digest {
            return self
                .suspend_for_feature_mismatch(
                    &current.run_id,
                    &current.feature_digest,
                    &active_feature_digest,
                )
                .await
                .map(Some);
        }
        let active_tool_digest = self.capture_tool_snapshot().await?.digest;
        if current.tool_snapshot_digest != active_tool_digest {
            return self
                .suspend_for_tool_snapshot_mismatch(
                    &current.run_id,
                    &current.tool_snapshot_digest,
                    &active_tool_digest,
                )
                .await
                .map(Some);
        }
        Ok(None)
    }

    async fn suspend_for_feature_mismatch(
        &self,
        run_id: &str,
        expected: &str,
        actual: &str,
    ) -> anyhow::Result<GraphRun> {
        let run_lock = self.run_lock(run_id).await;
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if !matches!(
            stored.value.status,
            GraphRunStatus::Planned | GraphRunStatus::Running
        ) || stored.value.running_node_id.is_some()
        {
            return Ok(stored.value);
        }
        let mut run = stored.value;
        let node_id = run
            .ready_node_ids
            .first()
            .cloned()
            .unwrap_or_else(|| "<run>".to_string());
        run.status = GraphRunStatus::Suspended;
        run.suspension = Some(GraphSuspension {
            reason: GraphSuspensionReason::FeatureUnavailable,
            node_id,
            execution_id: None,
            payload: json!({
                "code": "incompatible_feature_snapshot",
                "expected": expected,
                "actual": actual,
            }),
        });
        run.updated_at_ts = now_u64();
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::RunSuspended,
                json!({"reason": "incompatible_feature_snapshot"}),
            )],
        )?;
        Ok(self
            .store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?
            .value)
    }

    async fn suspend_for_tool_snapshot_mismatch(
        &self,
        run_id: &str,
        expected: &str,
        actual: &str,
    ) -> anyhow::Result<GraphRun> {
        let run_lock = self.run_lock(run_id).await;
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if !matches!(
            stored.value.status,
            GraphRunStatus::Planned | GraphRunStatus::Running
        ) || stored.value.running_node_id.is_some()
        {
            return Ok(stored.value);
        }
        let mut run = stored.value;
        let node_id = run
            .ready_node_ids
            .first()
            .cloned()
            .unwrap_or_else(|| "<run>".to_string());
        run.status = GraphRunStatus::Suspended;
        run.suspension = Some(GraphSuspension {
            reason: GraphSuspensionReason::IncompatibleTool,
            node_id,
            execution_id: None,
            payload: json!({
                "code": if expected.is_empty() {
                    "unverifiable_legacy_tool_snapshot"
                } else {
                    "incompatible_tool_snapshot"
                },
                "expectedDigest": expected,
                "actualDigest": actual,
                "recoverable": !expected.is_empty(),
            }),
        });
        run.updated_at_ts = now_u64();
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::RunSuspended,
                json!({"reason": "incompatible_tool_snapshot"}),
            )],
        )?;
        Ok(self
            .store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?
            .value)
    }

    fn driver_activity(&self) -> DriverActivity {
        self.active_drivers.fetch_add(1, Ordering::AcqRel);
        DriverActivity {
            active: self.active_drivers.clone(),
            idle: self.drivers_idle.clone(),
        }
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

    /// Execute at most one durable graph node.
    pub async fn step(&self, run_id: &str) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        if let Some(snapshot) = self.store.get_run(run_id)? {
            if let Some(suspended) = self.suspend_for_snapshot_mismatch(&snapshot.value).await? {
                return Ok(suspended);
            }
            if snapshot.value.running_node_id.is_none() {
                if let Some(cause) = snapshot.value.context.pending_change.clone() {
                    if let Some(changed) = self.replan_change(run_id, cause).await? {
                        return Ok(changed);
                    }
                } else if let Some(execution_id) = snapshot.value.context.pending_evidence.clone() {
                    if let Some(changed) = self
                        .consider_evidence(&snapshot.value, &execution_id)
                        .await?
                    {
                        return Ok(changed);
                    }
                }
            }
        }
        let run_lock = self.run_lock(run_id).await;
        let attempt = {
            let _guard = run_lock.lock().await;
            self.start_next_attempt(run_id)?
        };
        let Some(attempt) = attempt else {
            return self
                .store
                .get_run(run_id)?
                .map(|stored| stored.value)
                .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"));
        };

        let dispatch = if let Some(failure) = attempt.preflight_failure.clone() {
            DispatchResult::Failed(failure)
        } else {
            let delay = retry_backoff(&attempt.node.retry_policy, attempt.execution.attempt);
            if delay.is_zero() {
                self.dispatch(&attempt).await
            } else {
                let cancellation = self.cancellation_token(run_id).await;
                tokio::select! {
                    _ = cancellation.cancelled() => {
                        DispatchResult::Failed(cancelled_failure(attempt.node.effect_class))
                    }
                    _ = tokio::time::sleep(delay) => self.dispatch(&attempt).await,
                }
            }
        };

        let guard = run_lock.lock().await;
        let current = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if current.value.running_node_id.as_deref() != Some(attempt.node.node_id.as_str())
            || !matches!(
                current.value.status,
                GraphRunStatus::Running | GraphRunStatus::Planned
            )
        {
            return Ok(current.value);
        }

        let replan_failure = match &dispatch {
            DispatchResult::Failed(failure) => Some(failure.clone()),
            _ => None,
        };
        let result = match dispatch {
            DispatchResult::Completed(output) => {
                self.finish_success(current, &attempt, output, None, false)
            }
            DispatchResult::Failed(failure) => self.finish_failure(current, &attempt, failure),
            DispatchResult::ApprovalRequired(prompt) => {
                self.suspend_for_approval(current, &attempt, prompt)
            }
        }?;
        drop(guard);

        if result.status == GraphRunStatus::Failed {
            if let Some(failure) = &replan_failure {
                match self.try_replan(&result.run_id, failure).await {
                    Ok(Some(replanned)) => return Ok(replanned),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(
                            run_id = %result.run_id,
                            "graph replanning was not activated: {error}"
                        );
                    }
                }
            }
        }
        if matches!(
            result.status,
            GraphRunStatus::Running | GraphRunStatus::Completed
        ) && replan_failure.is_none()
            && matches!(
                attempt.node.kind,
                NodeKind::Tool { .. }
                    | NodeKind::RestrictedAgent { .. }
                    | NodeKind::OpaqueLegacy { .. }
            )
        {
            if let Some(replanned) = self
                .consider_evidence(&result, &attempt.execution.execution_id)
                .await?
            {
                return Ok(replanned);
            }
        }
        Ok(result)
    }

    pub async fn cancel(&self, run_id: &str) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        self.cancellation_token(run_id).await.cancel();
        let child_run_ids = self.store.live_children(run_id)?;
        for child_run_id in child_run_ids {
            if let Err(error) = Box::pin(self.cancel(&child_run_id)).await {
                tracing::warn!(
                    parent_run_id = %run_id,
                    child_run_id = %child_run_id,
                    "failed to cancel child graph: {error}"
                );
            }
        }
        let run_lock = self.run_lock(run_id).await;
        let guard = run_lock.lock().await;
        // A concurrent resume/effect transition may have installed a fresh
        // token while this cancellation waited for the run lock. Cancel the
        // current generation under the serialized state boundary as well.
        self.cancellation_token(run_id).await.cancel();
        let late_child_run_ids = self.store.live_children(run_id)?;
        for child_run_id in late_child_run_ids {
            if let Err(error) = Box::pin(self.cancel(&child_run_id)).await {
                tracing::warn!(
                    parent_run_id = %run_id,
                    child_run_id = %child_run_id,
                    "failed to cancel late-created child graph: {error}"
                );
            }
        }
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        let failed_can_replan = stored.value.status == GraphRunStatus::Failed
            && self.failed_run_has_replan_budget(&stored.value)?;
        if is_terminal(stored.value.status) && !failed_can_replan {
            let result = stored.value;
            drop(guard);
            self.release_run_handles(run_id).await;
            return Ok(result);
        }

        if let Some(node_id) = stored.value.running_node_id.clone() {
            if let Some(node) = self.latest_running_execution(run_id, &node_id)? {
                let result = self.cancel_running_node(stored, node)?;
                drop(guard);
                self.release_run_handles(run_id).await;
                return Ok(result);
            }
        }

        if let Some((execution, receipt)) = self.unresolved_effect_execution(run_id)? {
            let result = self.cancel_unresolved_effect(stored, execution, receipt)?;
            drop(guard);
            self.release_run_handles(run_id).await;
            return Ok(result);
        }

        let mut run = stored.value;
        run.status = GraphRunStatus::Cancelled;
        run.running_node_id = None;
        run.suspension = None;
        run.error = Some("cancelled by user".to_string());
        run.updated_at_ts = now_u64();
        run.completed_at_ts = Some(run.updated_at_ts);
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::RunCancelled,
                json!({"reason": "user"}),
            )],
        )?;
        let result = self
            .store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?
            .value;
        drop(guard);
        self.release_run_handles(run_id).await;
        Ok(result)
    }

    pub async fn suspend(&self, run_id: &str, reason: Value) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id).await;
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if stored.value.running_node_id.is_some() {
            anyhow::bail!("cannot manually suspend a graph while a node is executing");
        }
        if !matches!(
            stored.value.status,
            GraphRunStatus::Planned | GraphRunStatus::Running
        ) {
            anyhow::bail!("graph run is not active");
        }
        let mut run = stored.value;
        let node_id = run
            .ready_node_ids
            .first()
            .cloned()
            .unwrap_or_else(|| "<run>".to_string());
        run.status = GraphRunStatus::Suspended;
        run.suspension = Some(GraphSuspension {
            reason: GraphSuspensionReason::Manual,
            node_id,
            execution_id: None,
            payload: reason,
        });
        run.updated_at_ts = now_u64();
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::RunSuspended,
                json!({"reason": "manual"}),
            )],
        )?;
        Ok(self
            .store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?
            .value)
    }

    pub async fn resume(&self, run_id: &str) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id).await;
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if stored.value.status != GraphRunStatus::Suspended {
            anyhow::bail!("graph run is not suspended");
        }
        self.ensure_operator_lineage(&stored.value)?;
        let suspension = stored
            .value
            .suspension
            .clone()
            .ok_or_else(|| anyhow::anyhow!("suspended graph has no suspension record"))?;
        if matches!(
            suspension.reason,
            GraphSuspensionReason::Approval | GraphSuspensionReason::EffectUnknown
        ) {
            anyhow::bail!(
                "suspension requires explicit {} resolution",
                match suspension.reason {
                    GraphSuspensionReason::Approval => "approval",
                    _ => "effect",
                }
            );
        }
        match suspension.reason {
            GraphSuspensionReason::FeatureUnavailable => {
                let actual = self.feature_snapshot.read().await.digest.clone();
                anyhow::ensure!(
                    stored.value.feature_digest == actual,
                    "cannot resume graph run: feature snapshot mismatch remains"
                );
            }
            GraphSuspensionReason::IncompatibleTool => {
                let actual = self.capture_tool_snapshot().await?.digest;
                anyhow::ensure!(
                    !stored.value.tool_snapshot_digest.is_empty(),
                    "cannot resume graph run: legacy generation-only tool snapshot is unverifiable"
                );
                anyhow::ensure!(
                    stored.value.tool_snapshot_digest == actual,
                    "cannot resume graph run: tool snapshot mismatch remains"
                );
            }
            GraphSuspensionReason::Approval
            | GraphSuspensionReason::EffectUnknown
            | GraphSuspensionReason::Manual => {}
        }

        let result = if let Some(node_id) = stored.value.running_node_id.clone() {
            let node = self
                .suspension_execution(run_id, &suspension, NodeExecutionStatus::Suspended)?
                .ok_or_else(|| anyhow::anyhow!("suspended node execution is missing"))?;
            if node.value.node_id != node_id {
                anyhow::bail!("suspension execution does not match the running node");
            }
            let mut run = stored.value;
            run.status = GraphRunStatus::Running;
            run.running_node_id = None;
            run.suspension = None;
            run.error = None;
            run.updated_at_ts = now_u64();
            let mut execution = node.value;
            if let Some(mut expansion) = execution.expansion.clone() {
                expansion.attempt = expansion.attempt.saturating_add(1);
                push_front_expansion_work(&mut run.state, &execution.node_id, expansion)?;
                run.state_revision = run.state_revision.saturating_add(1);
            }
            push_ready(&mut run.ready_node_ids, execution.node_id.clone());
            execution.status = NodeExecutionStatus::Interrupted;
            execution.completed_at_ts = Some(run.updated_at_ts);
            execution.error_code = Some("resumed".to_string());
            execution.error = Some("previous suspended attempt was superseded".to_string());
            let events = append_events(
                &mut run,
                vec![EventSpec::node(
                    RunEventKind::RunResumed,
                    &execution.execution_id,
                    json!({"nodeId": execution.node_id}),
                )],
            )?;
            self.store
                .commit_checkpoint(
                    CasWrite::update(run, stored.revision),
                    CasWrite::update(execution, node.revision),
                    None,
                    events,
                )?
                .value
        } else {
            let mut run = stored.value;
            run.status = GraphRunStatus::Running;
            run.suspension = None;
            run.error = None;
            run.updated_at_ts = now_u64();
            let events = append_events(
                &mut run,
                vec![EventSpec::run(RunEventKind::RunResumed, json!({}))],
            )?;
            self.store
                .commit_run_events(CasWrite::update(run, stored.revision), events)?
                .value
        };
        self.replace_cancellation_token(run_id).await;
        Ok(result)
    }

    pub async fn resolve_approval(
        &self,
        run_id: &str,
        approved: bool,
        payload: Value,
    ) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id).await;
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        self.ensure_operator_lineage(&stored.value)?;
        let suspension = stored
            .value
            .suspension
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("graph run is not awaiting approval"))?;
        if stored.value.status != GraphRunStatus::Suspended
            || suspension.reason != GraphSuspensionReason::Approval
        {
            anyhow::bail!("graph run is not awaiting approval");
        }
        let node_id = suspension.node_id.clone();
        let execution = self
            .suspension_execution(run_id, suspension, NodeExecutionStatus::Suspended)?
            .ok_or_else(|| anyhow::anyhow!("approval node execution is missing"))?;
        let plan = self.active_plan(&stored.value)?;
        let node = graph_node(&plan.value.graph, &node_id)?.clone();
        let attempt = StartedAttempt {
            run: stored.value.clone(),
            node,
            execution: execution.value,
            idempotency_key: None,
            preflight_failure: None,
            prior_effect_uncertain: false,
        };
        let output = NodeExecutionOutput {
            context_sources: Vec::new(),
            output: json!({
                "approved": approved,
                "payload": payload,
            }),
            external_receipt_id: None,
        };
        let mut result = self.finish_success(stored, &attempt, output, Some(approved), false)?;
        self.replace_cancellation_token(run_id).await;
        result.suspension = None;
        Ok(result)
    }

    pub async fn resolve_effect(
        &self,
        run_id: &str,
        resolution: EffectResolution,
    ) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id).await;
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        self.ensure_operator_lineage(&stored.value)?;
        let suspension = stored
            .value
            .suspension
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("graph run has no unresolved effect"))?;
        if stored.value.status != GraphRunStatus::EffectUnknown
            || suspension.reason != GraphSuspensionReason::EffectUnknown
        {
            anyhow::bail!("graph run has no unresolved effect");
        }
        let node_id = suspension.node_id.clone();
        let execution = self
            .suspension_execution(run_id, suspension, NodeExecutionStatus::EffectUnknown)?
            .ok_or_else(|| anyhow::anyhow!("unknown-effect node execution is missing"))?;
        if execution.value.status != NodeExecutionStatus::EffectUnknown {
            anyhow::bail!("latest node execution is not effect-unknown");
        }
        let plan = self.active_plan(&stored.value)?;
        let node = graph_node(&plan.value.graph, &node_id)?.clone();
        self.prepare_descendants_for_effect_resolution(
            run_id,
            &execution.value.execution_id,
            &execution.value.child_run_ids,
            &resolution,
        )
        .await?;

        let result = match resolution {
            EffectResolution::Committed {
                output,
                external_receipt_id,
            } => {
                self.validate_resolved_effect_output(
                    &stored.value.tool_snapshot_digest,
                    &node,
                    &output,
                )
                .await?;
                if external_receipt_id
                    .as_deref()
                    .is_some_and(|receipt| receipt.is_empty() || receipt.len() > 4_096)
                {
                    anyhow::bail!("external effect receipt id must be 1..=4096 bytes");
                }
                let attempt = StartedAttempt {
                    run: stored.value.clone(),
                    node,
                    execution: execution.value,
                    idempotency_key: None,
                    preflight_failure: None,
                    prior_effect_uncertain: true,
                };
                self.finish_success(
                    stored,
                    &attempt,
                    NodeExecutionOutput {
                        context_sources: Vec::new(),
                        output,
                        external_receipt_id,
                    },
                    None,
                    true,
                )?
            }
            EffectResolution::NotCommitted { retry } => {
                let mut run = stored.value;
                let mut node_execution = execution.value;
                node_execution.status = if retry {
                    NodeExecutionStatus::Interrupted
                } else {
                    NodeExecutionStatus::Failed
                };
                node_execution.error_code = Some("effect_resolved_not_committed".to_string());
                node_execution.error =
                    Some("operator confirmed the external effect did not commit".to_string());
                let effect = if let Some(effect_key) = node_execution.effect_key.as_deref() {
                    self.store.get_effect(run_id, effect_key)?
                } else {
                    None
                }
                .map(|stored| {
                    let mut receipt = stored.value;
                    receipt.status = EffectReceiptStatus::NotCommitted;
                    CasWrite::update(receipt, stored.revision)
                });
                run.running_node_id = None;
                run.suspension = None;
                run.updated_at_ts = now_u64();
                let mut specs = vec![EventSpec::node(
                    RunEventKind::EffectResolved,
                    &node_execution.execution_id,
                    json!({"committed": false, "retry": retry}),
                )];
                if retry {
                    run.status = GraphRunStatus::Running;
                    run.error = None;
                    run.completed_at_ts = None;
                    if let Some(mut expansion) = node_execution.expansion.clone() {
                        expansion.attempt = expansion.attempt.saturating_add(1);
                        push_front_expansion_work(
                            &mut run.state,
                            &node_execution.node_id,
                            expansion,
                        )?;
                        run.state_revision = run.state_revision.saturating_add(1);
                    }
                    push_ready(&mut run.ready_node_ids, node_execution.node_id.clone());
                    specs.push(EventSpec::node(
                        RunEventKind::NodeReady,
                        &node_execution.execution_id,
                        json!({"nodeId": node_execution.node_id, "operatorResolved": true}),
                    ));
                    specs.push(EventSpec::node(
                        RunEventKind::RunResumed,
                        &node_execution.execution_id,
                        json!({"reason": "effectNotCommitted"}),
                    ));
                } else {
                    run.status = GraphRunStatus::Failed;
                    run.error = node_execution.error.clone();
                    run.completed_at_ts = Some(run.updated_at_ts);
                    specs.push(EventSpec::node(
                        RunEventKind::RunFailed,
                        &node_execution.execution_id,
                        json!({"reason": "effectNotCommitted"}),
                    ));
                }
                let events = append_events(&mut run, specs)?;
                self.store
                    .commit_checkpoint(
                        CasWrite::update(run, stored.revision),
                        CasWrite::update(node_execution, execution.revision),
                        effect,
                        events,
                    )?
                    .value
            }
        };
        self.replace_cancellation_token(run_id).await;
        Ok(result)
    }

    pub async fn recover_incomplete(&self) -> anyhow::Result<GraphRecoveryReport> {
        let mut report = GraphRecoveryReport::default();
        for stored in self.store.list_runs(usize::MAX)? {
            if !matches!(
                stored.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning
            ) {
                continue;
            }
            if stored.value.work_owner.is_none() {
                report.recovered_run_ids.push(stored.value.run_id.clone());
            }
            if stored.value.status == GraphRunStatus::Replanning {
                self.fail_interrupted_replanning(stored)?;
                continue;
            }
            self.replace_cancellation_token(&stored.value.run_id).await;
            let Some(node_id) = stored.value.running_node_id.clone() else {
                report.resumed += 1;
                report.resumable_run_ids.push(stored.value.run_id);
                continue;
            };
            let Some(execution) = self.latest_running_execution(&stored.value.run_id, &node_id)?
            else {
                self.fail_inconsistent_recovery(
                    stored,
                    "running graph node has no durable running execution",
                )?;
                continue;
            };
            if execution.value.effect_class == EffectClass::NonIdempotentWrite
                || stored.value.work_owner.is_some()
                    && execution.value.effect_class == EffectClass::IdempotentWrite
            {
                self.mark_recovery_effect_unknown(stored, execution)?;
                report.effect_unknown += 1;
            } else {
                let run_id = stored.value.run_id.clone();
                self.requeue_interrupted(stored, execution)?;
                report.resumed += 1;
                report.resumable_run_ids.push(run_id);
            }
        }

        // Recovery is intentionally two-pass. The first pass establishes the
        // durable post-restart status of every run. Only then is it safe to
        // decide whether a child may resume: its parent may have just been
        // quarantined as EffectUnknown or failed as an inconsistent run.
        let mut resumable_run_ids = Vec::with_capacity(report.resumable_run_ids.len());
        for run_id in std::mem::take(&mut report.resumable_run_ids) {
            let stored = self
                .store
                .get_run(&run_id)?
                .ok_or_else(|| anyhow::anyhow!("recovered graph run '{run_id}' is missing"))?;
            if !matches!(
                stored.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running
            ) {
                // An earlier orphan cancellation may already have reached this
                // descendant while walking the same recovery candidate set.
                continue;
            }

            if stored.value.work_owner.is_some() {
                continue;
            }
            if let Some(reason) = self.inactive_ancestor_reason(&stored.value)? {
                tracing::warn!(
                    run_id = %run_id,
                    parent_run_id = ?stored.value.parent_run_id,
                    reason = %reason,
                    "cancelling recovered child graph with inactive lineage"
                );
                self.cancel(&run_id).await?;
                continue;
            }
            resumable_run_ids.push(run_id);
        }
        report.resumable_run_ids = resumable_run_ids;
        report.resumed = report.resumable_run_ids.len();
        Ok(report)
    }

    /// Returns why a child run cannot safely resume, if any.
    ///
    /// A recovered child is runnable only while every ancestor is itself in an
    /// active state. Terminal, suspended, or replanning ancestors cannot be
    /// assumed to still be waiting for the child. Missing or cyclic lineage is
    /// treated conservatively as inactive rather than allowing an orphan to
    /// execute side effects.
    fn inactive_ancestor_reason(&self, run: &GraphRun) -> anyhow::Result<Option<String>> {
        let mut ancestor_id = run.parent_run_id.clone();
        let mut visited = HashSet::new();
        let mut depth = 0_usize;

        while let Some(current_id) = ancestor_id {
            if !visited.insert(current_id.clone()) {
                return Ok(Some(format!(
                    "ancestor lineage contains a cycle at '{current_id}'"
                )));
            }
            depth = depth.saturating_add(1);
            if depth > 128 {
                return Ok(Some(
                    "ancestor lineage exceeds the recovery safety bound".to_string(),
                ));
            }

            let Some(ancestor) = self.store.get_run(&current_id)? else {
                return Ok(Some(format!(
                    "ancestor graph run '{current_id}' is missing"
                )));
            };
            if !matches!(
                ancestor.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running
            ) {
                return Ok(Some(format!(
                    "ancestor graph run '{}' is {:?}",
                    current_id, ancestor.value.status
                )));
            }
            ancestor_id = ancestor.value.parent_run_id;
        }

        Ok(None)
    }

    async fn try_replan(
        &self,
        run_id: &str,
        failure: &NodeExecutionFailure,
    ) -> anyhow::Result<Option<GraphRun>> {
        if failure.effect_unknown || failure.code == "cancelled" {
            return Ok(None);
        }
        let Some(snapshot) = self.store.get_run(run_id)? else {
            return Ok(None);
        };
        if snapshot.value.status != GraphRunStatus::Failed {
            return Ok(None);
        }
        let failed = self
            .store
            .list_node_executions(run_id)?
            .into_iter()
            .filter(|execution| {
                execution.value.plan_revision == snapshot.value.active_plan_revision
                    && execution.value.status == NodeExecutionStatus::Failed
            })
            .max_by_key(|execution| execution.value.completed_at_ts)
            .ok_or_else(|| anyhow::anyhow!("failed graph run has no failed execution"))?
            .value;
        self.replan_change(
            run_id,
            super::model::ReplanCause::ExecutionFailure {
                execution_id: failed.execution_id,
                node_id: failed.node_id,
            },
        )
        .await
    }

    async fn restore_failed_replan(&self, run_id: &str, error: &str) -> anyhow::Result<()> {
        let run_lock = self.run_lock(run_id).await;
        let _guard = run_lock.lock().await;
        let Some(stored) = self.store.get_run(run_id)? else {
            return Ok(());
        };
        if stored.value.status != GraphRunStatus::Replanning {
            return Ok(());
        }
        let mut run = stored.value;
        run.status = GraphRunStatus::Failed;
        run.error = Some(format!("replanning failed: {error}"));
        run.updated_at_ts = now_u64();
        run.completed_at_ts = Some(run.updated_at_ts);
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::ReplanFailed,
                json!({"error": error}),
            )],
        )?;
        self.store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?;
        Ok(())
    }

    fn failed_run_has_replan_budget(&self, run: &GraphRun) -> anyhow::Result<bool> {
        if self.planner.is_none() {
            return Ok(false);
        }
        let plan = self.active_plan(run)?;
        Ok(run.replan_count < plan.value.graph.limits.max_replans)
    }

    fn start_next_attempt(&self, run_id: &str) -> anyhow::Result<Option<StartedAttempt>> {
        let mut stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if !matches!(
            stored.value.status,
            GraphRunStatus::Planned | GraphRunStatus::Running
        ) {
            return Ok(None);
        }
        if stored.value.running_node_id.is_some() {
            anyhow::bail!("graph run already has a running node");
        }
        if stored.value.context.pending_change.is_some()
            || stored.value.context.pending_evidence.is_some()
        {
            return Ok(None);
        }
        if stored.value.status == GraphRunStatus::Planned {
            let mut run = stored.value;
            run.status = GraphRunStatus::Running;
            run.updated_at_ts = now_u64();
            let events = append_events(
                &mut run,
                vec![EventSpec::run(RunEventKind::PlanActivated, json!({}))],
            )?;
            stored = self
                .store
                .commit_run_events(CasWrite::update(run, stored.revision), events)?;
        }

        if stored.value.ready_node_ids.is_empty() {
            return Ok(Some(self.finish_empty_frontier(stored)?));
        }

        let plan = self.active_plan(&stored.value)?;
        let node_id = stored.value.ready_node_ids[0].clone();
        let node = graph_node(&plan.value.graph, &node_id)?.clone();
        let executions = self.store.list_node_executions(run_id)?;
        let expansion = peek_expansion_work(&stored.value.state, &node_id)?;
        let attempt = expansion.as_ref().map_or_else(
            || {
                executions
                    .iter()
                    .filter(|execution| {
                        execution.value.plan_revision == stored.value.active_plan_revision
                            && execution.value.node_id == node_id
                            && execution.value.expansion.is_none()
                    })
                    .map(|execution| execution.value.attempt)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1)
            },
            |expansion| expansion.attempt,
        );
        let interrupted_attempts = executions
            .iter()
            .filter(|execution| {
                execution.value.plan_revision == stored.value.active_plan_revision
                    && execution.value.node_id == node_id
                    && execution.value.status == NodeExecutionStatus::Interrupted
                    && same_expansion(execution.value.expansion.as_ref(), expansion.as_ref())
            })
            .count() as u32;
        let durable_attempt_limit = node
            .retry_policy
            .max_attempts
            .max(1)
            .saturating_add(interrupted_attempts);
        if attempt > durable_attempt_limit {
            anyhow::bail!("node '{node_id}' exceeded its durable attempt limit");
        }

        let expansion_item = expansion
            .as_ref()
            .map(|work| (work.item_name.as_str(), &work.item));
        let context = BindingContext {
            inputs: &stored.value.inputs,
            state: &stored.value.state,
            expansion_item,
        };
        let mut preflight_failure = None;
        let mut input = match build_node_input(&node, &context) {
            Ok(input) => input,
            Err(error) => {
                let error_code = if error
                    .downcast_ref::<MaterializedNodeInputTooLarge>()
                    .is_some()
                {
                    "input_too_large"
                } else {
                    "binding_error"
                };
                preflight_failure = Some(NodeExecutionFailure::permanent(
                    error_code,
                    error.to_string(),
                ));
                Value::Null
            }
        };
        if preflight_failure.is_none() {
            match serde_json::to_vec(&input) {
                Ok(encoded) if encoded.len() > MAX_NODE_INPUT_BYTES => {
                    preflight_failure = Some(NodeExecutionFailure::permanent(
                        "input_too_large",
                        format!(
                            "materialized node input is {} bytes; maximum is \
                             {MAX_NODE_INPUT_BYTES}",
                            encoded.len()
                        ),
                    ));
                    // Do not durably copy an oversized value merely to record
                    // that it was rejected before dispatch.
                    input = Value::Null;
                }
                Ok(_) => {}
                Err(error) => {
                    preflight_failure = Some(NodeExecutionFailure::permanent(
                        "invalid_input",
                        error.to_string(),
                    ));
                    input = Value::Null;
                }
            }
        }
        let input_hash = stable_hash(&input)?;
        if preflight_failure.is_none() {
            if let Err(error) =
                self.reject_duplicate_effect(&stored.value, &node, &input, expansion.as_ref())
            {
                preflight_failure = Some(NodeExecutionFailure::permanent(
                    "completed_effect_replay",
                    error.to_string(),
                ));
            }
        }
        let effect_identity = expansion.as_ref().map_or_else(
            || node_id.clone(),
            |work| format!("{node_id}#{}", work.index),
        );
        let write_effect_key = node.effect_class.is_write().then(|| {
            stable_effect_key(run_id, stored.value.active_plan_revision, &effect_identity)
        });
        let resolved_idempotency_key = if let Some(binding) = node.idempotency_key.as_ref() {
            match resolve_value(binding, &context) {
                Ok(value) => match value_to_idempotency_key(value) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        preflight_failure = Some(NodeExecutionFailure::permanent(
                            "invalid_idempotency_key",
                            error.to_string(),
                        ));
                        None
                    }
                },
                Err(error) => {
                    preflight_failure = Some(NodeExecutionFailure::permanent(
                        "idempotency_binding_error",
                        error.to_string(),
                    ));
                    None
                }
            }
        } else {
            None
        };
        let idempotency_key = if node.idempotency_key.is_some() {
            resolved_idempotency_key.map(|business_key| {
                write_effect_key
                    .as_ref()
                    .map_or(business_key.clone(), |effect_key| {
                        scoped_idempotency_key(effect_key, &business_key)
                    })
            })
        } else {
            write_effect_key.clone()
        };
        let now = now_u64();
        let execution_id = execution_id(
            run_id,
            stored.value.active_plan_revision,
            &node_id,
            expansion.as_ref().map(|work| work.index),
            attempt,
        );
        let execution = NodeExecution {
            schema_version: GRAPH_SCHEMA_VERSION,
            execution_id: execution_id.clone(),
            run_id: run_id.to_string(),
            plan_revision: stored.value.active_plan_revision,
            node_id: node_id.clone(),
            attempt,
            expansion: expansion.clone(),
            status: NodeExecutionStatus::Running,
            effect_class: node.effect_class,
            effect_key: write_effect_key.clone(),
            child_run_ids: Vec::new(),
            input: input.clone(),
            output: None,
            input_hash: input_hash.clone(),
            output_hash: None,
            state_revision_read: stored
                .value
                .state_revision
                .saturating_add(u64::from(expansion.is_some())),
            state_revision_written: None,
            started_at_ts: now,
            completed_at_ts: None,
            error_code: None,
            error: None,
        };
        let mut prior_effect_uncertain = false;
        let effect = if let Some(effect_key) = write_effect_key {
            let existing = self.store.get_effect(run_id, &effect_key)?;
            prior_effect_uncertain = existing.as_ref().is_some_and(|stored| {
                matches!(
                    stored.value.status,
                    EffectReceiptStatus::Prepared | EffectReceiptStatus::Unknown
                )
            });
            let resolved_idempotency_key = idempotency_key.clone().unwrap_or_default();
            let identity_changed = existing.as_ref().is_some_and(|stored| {
                stored.value.request_hash != input_hash
                    || stored.value.idempotency_key != resolved_idempotency_key
            });
            if identity_changed {
                preflight_failure = Some(NodeExecutionFailure::effect_unknown(
                    "idempotency_identity_changed",
                    "durable effect receipt does not match the retried request or idempotency key",
                ));
            }
            if !identity_changed
                && existing.as_ref().is_some_and(|stored| {
                    matches!(
                        stored.value.status,
                        EffectReceiptStatus::Committed
                            | EffectReceiptStatus::Unknown
                            | EffectReceiptStatus::PartiallyCommitted
                            | EffectReceiptStatus::Compensated
                    )
                })
            {
                preflight_failure = Some(NodeExecutionFailure::effect_unknown(
                    "effect_receipt_already_resolved",
                    "durable effect receipt is already committed, compensated, or unresolved",
                ));
            }
            let receipt = match existing.as_ref() {
                Some(stored) if identity_changed => stored.value.clone(),
                Some(stored) => {
                    let mut receipt = stored.value.clone();
                    if preflight_failure.is_none()
                        && receipt.status == EffectReceiptStatus::NotCommitted
                    {
                        receipt.status = EffectReceiptStatus::Prepared;
                        receipt.external_receipt_id = None;
                        receipt.result_hash = None;
                        receipt.committed_at_ts = None;
                    }
                    receipt
                }
                None => EffectReceipt {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    effect_key,
                    run_id: run_id.to_string(),
                    plan_revision: stored.value.active_plan_revision,
                    node_id: node_id.clone(),
                    effect_class: node.effect_class,
                    status: if preflight_failure.is_some() {
                        EffectReceiptStatus::NotCommitted
                    } else {
                        EffectReceiptStatus::Prepared
                    },
                    request_hash: input_hash,
                    idempotency_key: resolved_idempotency_key,
                    external_receipt_id: existing
                        .as_ref()
                        .and_then(|stored| stored.value.external_receipt_id.clone()),
                    result_hash: None,
                    prepared_at_ts: existing
                        .as_ref()
                        .map_or(now, |stored| stored.value.prepared_at_ts),
                    committed_at_ts: None,
                },
            };
            Some(match existing {
                Some(stored) => CasWrite::update(receipt, stored.revision),
                None => CasWrite::create(receipt),
            })
        } else {
            None
        };

        let effect_prepared = preflight_failure.is_none()
            && effect
                .as_ref()
                .is_some_and(|effect| effect.value.status == EffectReceiptStatus::Prepared);
        let mut run = stored.value;
        run.ready_node_ids.remove(0);
        if expansion.is_some() {
            pop_expansion_work(&mut run.state, &node_id)?;
            run.state_revision = run.state_revision.saturating_add(1);
        }
        run.running_node_id = Some(node_id);
        run.status = GraphRunStatus::Running;
        run.suspension = None;
        run.error = None;
        run.updated_at_ts = now;
        let mut event_specs = Vec::new();
        if effect_prepared {
            event_specs.push(EventSpec::node(
                RunEventKind::EffectPrepared,
                &execution_id,
                json!({"effectKey": execution.effect_key}),
            ));
        }
        event_specs.push(EventSpec::node(
            RunEventKind::NodeStarted,
            &execution_id,
            json!({
                "nodeId": execution.node_id,
                "attempt": attempt,
                "expansion": execution.expansion,
            }),
        ));
        let events = append_events(&mut run, event_specs)?;
        let updated = self.store.commit_checkpoint(
            CasWrite::update(run, stored.revision),
            CasWrite::create(execution.clone()),
            effect,
            events,
        )?;

        Ok(Some(StartedAttempt {
            run: updated.value,
            node,
            execution,
            idempotency_key,
            preflight_failure,
            prior_effect_uncertain,
        }))
    }

    fn finish_empty_frontier(&self, stored: Stored<GraphRun>) -> anyhow::Result<StartedAttempt> {
        let mut run = stored.value;
        run.status = GraphRunStatus::Failed;
        run.error = Some("graph has no ready node and no completed terminal".to_string());
        run.completed_at_ts = Some(now_u64());
        run.updated_at_ts = run.completed_at_ts.unwrap_or_else(now_u64);
        let error = run.error.clone();
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::RunFailed,
                json!({"error": error}),
            )],
        )?;
        self.store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?;
        anyhow::bail!("graph has no ready node and no completed terminal")
    }

    async fn dispatch(&self, attempt: &StartedAttempt) -> DispatchResult {
        let current = match self.capture_tool_snapshot().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return DispatchResult::Failed(NodeExecutionFailure::permanent(
                    "tool_snapshot_unavailable",
                    error.to_string(),
                ));
            }
        };
        if attempt.run.tool_snapshot_digest != current.digest {
            return DispatchResult::Failed(NodeExecutionFailure::permanent(
                "incompatible_tool_snapshot",
                format!(
                    "tool snapshot changed before dispatch: expected {}, actual {}",
                    attempt.run.tool_snapshot_digest, current.digest
                ),
            ));
        }
        let run_context = context_run(&attempt.run);
        if let Err(error) = self
            .validate_references(&run_context, attempt.run.context.references.clone())
            .await
        {
            return DispatchResult::Failed(NodeExecutionFailure::permanent(
                "stale_context",
                error.to_string(),
            ));
        }
        match &attempt.node.kind {
            NodeKind::Guard { predicate } => {
                let context = BindingContext {
                    inputs: &attempt.run.inputs,
                    state: &attempt.run.state,
                    expansion_item: None,
                };
                match evaluate_predicate(predicate, &context) {
                    Ok(matched) => DispatchResult::Completed(NodeExecutionOutput {
                        context_sources: Vec::new(),
                        output: json!({"matched": matched}),
                        external_receipt_id: None,
                    }),
                    Err(error) => DispatchResult::Failed(NodeExecutionFailure::permanent(
                        "guard_error",
                        error.to_string(),
                    )),
                }
            }
            NodeKind::Approval { prompt } => DispatchResult::ApprovalRequired(prompt.clone()),
            NodeKind::Expand {
                items,
                item_name,
                max_items,
            } => {
                let context = BindingContext {
                    inputs: &attempt.run.inputs,
                    state: &attempt.run.state,
                    expansion_item: None,
                };
                match resolve_value(items, &context) {
                    Ok(Value::Array(items)) if items.len() <= *max_items => {
                        DispatchResult::Completed(NodeExecutionOutput {
                            context_sources: Vec::new(),
                            output: json!({
                                "itemName": item_name,
                                "items": items,
                            }),
                            external_receipt_id: None,
                        })
                    }
                    Ok(Value::Array(items)) => {
                        DispatchResult::Failed(NodeExecutionFailure::permanent(
                            "expand_limit",
                            format!(
                                "expand node produced {} items; maximum is {max_items}",
                                items.len()
                            ),
                        ))
                    }
                    Ok(_) => DispatchResult::Failed(NodeExecutionFailure::permanent(
                        "expand_type",
                        "expand binding must resolve to an array",
                    )),
                    Err(error) => DispatchResult::Failed(NodeExecutionFailure::permanent(
                        "expand_binding",
                        error.to_string(),
                    )),
                }
            }
            NodeKind::Join { mode } => DispatchResult::Completed(NodeExecutionOutput {
                context_sources: Vec::new(),
                output: json!({
                    "joined": true,
                    "mode": match mode {
                        JoinMode::All => "all",
                        JoinMode::Any => "any",
                    },
                }),
                external_receipt_id: None,
            }),
            NodeKind::Subgraph {
                template_id,
                version,
            } => self.dispatch_subgraph(attempt, template_id, *version).await,
            NodeKind::Tool { .. }
            | NodeKind::RestrictedAgent { .. }
            | NodeKind::OpaqueLegacy { .. } => {
                let request = NodeExecutionRequest {
                    execution_id: attempt.execution.execution_id.clone(),
                    run_id: attempt.run.run_id.clone(),
                    thread_id: attempt.run.thread_id.clone(),
                    plan_revision: attempt.run.active_plan_revision,
                    tool_snapshot_digest: attempt.run.tool_snapshot_digest.clone(),
                    node: attempt.node.clone(),
                    input: attempt.execution.input.clone(),
                    attempt: attempt.execution.attempt,
                    idempotency_key: attempt.idempotency_key.clone(),
                };
                let cancellation = self.cancellation_token(&attempt.run.run_id).await;
                let lifetime = crate::runtime::blocking::Attempt {
                    stop: cancellation.child_token(),
                    ..Default::default()
                };
                let _cancel_on_drop = lifetime.stop.clone().drop_guard();
                let execute = lifetime.scope(self.executor.execute(request));
                let result = if let Some(timeout_ms) = attempt.node.timeout_ms {
                    tokio::select! {
                        _ = cancellation.cancelled() => {
                            Err(cancelled_failure(attempt.node.effect_class))
                        }
                        result = tokio::time::timeout(Duration::from_millis(timeout_ms), execute) => {
                            match result {
                                Ok(result) => result,
                                Err(_) => Err(timeout_failure(attempt.node.effect_class)),
                            }
                        }
                    }
                } else {
                    tokio::select! {
                        _ = cancellation.cancelled() => {
                            Err(cancelled_failure(attempt.node.effect_class))
                        }
                        result = execute => result,
                    }
                };
                lifetime.stop.cancel();
                lifetime.jobs.drain().await;
                let new_child_run_ids = match self.store.list_child_run_ids_for_execution(
                    &attempt.run.run_id,
                    &attempt.execution.execution_id,
                    17,
                ) {
                    Ok(children) if children.len() <= 16 => children,
                    Ok(children) => {
                        let all_children = self
                            .store
                            .list_child_run_ids_for_execution(
                                &attempt.run.run_id,
                                &attempt.execution.execution_id,
                                usize::MAX,
                            )
                            .unwrap_or(children);
                        let _ = self.cancel_child_runs(&all_children).await;
                        return DispatchResult::Failed(post_dispatch_graph_failure(
                            attempt.node.effect_class,
                            "child_lineage_limit",
                            anyhow::anyhow!(
                                "node execution created {} child graph roots; maximum is 16",
                                all_children.len()
                            ),
                        ));
                    }
                    Err(error) => {
                        return DispatchResult::Failed(post_dispatch_graph_failure(
                            attempt.node.effect_class,
                            "child_lineage_lookup_failed",
                            error,
                        ))
                    }
                };
                if !new_child_run_ids.is_empty() {
                    if let Err(error) = self.store.link_child_runs(
                        &attempt.run.run_id,
                        &attempt.execution.execution_id,
                        &new_child_run_ids,
                    ) {
                        let _ = self.cancel_child_runs(&new_child_run_ids).await;
                        return DispatchResult::Failed(post_dispatch_graph_failure(
                            attempt.node.effect_class,
                            "child_lineage_link_failed",
                            error,
                        ));
                    }
                }
                if result.is_err() {
                    if let Err(error) = self.cancel_child_runs(&new_child_run_ids).await {
                        return DispatchResult::Failed(post_dispatch_graph_failure(
                            attempt.node.effect_class,
                            "child_lineage_cleanup_failed",
                            error,
                        ));
                    }
                }
                match result {
                    Ok(output) => DispatchResult::Completed(output),
                    Err(error) => DispatchResult::Failed(error),
                }
            }
        }
    }

    async fn dispatch_subgraph(
        &self,
        attempt: &StartedAttempt,
        template_id: &str,
        version: u64,
    ) -> DispatchResult {
        let Some(template) = (match self.store.get_template_version(template_id, version) {
            Ok(template) => template,
            Err(error) => {
                return DispatchResult::Failed(NodeExecutionFailure::permanent(
                    "subgraph_lookup",
                    error.to_string(),
                ))
            }
        }) else {
            return DispatchResult::Failed(NodeExecutionFailure::permanent(
                "subgraph_missing",
                format!("workflow template '{template_id}' version {version} does not exist"),
            ));
        };
        if self
            .store
            .get_alias(template_id)
            .ok()
            .flatten()
            .is_some_and(|alias| alias.value.disabled_versions.contains(&version))
        {
            return DispatchResult::Failed(NodeExecutionFailure::permanent(
                "subgraph_disabled",
                format!("workflow template '{template_id}' version {version} is disabled"),
            ));
        }
        let depth = match self.subgraph_depth(&attempt.run) {
            Ok(depth) => depth,
            Err(error) => {
                return DispatchResult::Failed(NodeExecutionFailure::permanent(
                    "subgraph_lineage",
                    error.to_string(),
                ))
            }
        };
        let plan = match self.active_plan(&attempt.run) {
            Ok(plan) => plan,
            Err(error) => {
                return DispatchResult::Failed(NodeExecutionFailure::permanent(
                    "subgraph_plan",
                    error.to_string(),
                ))
            }
        };
        if depth >= plan.value.graph.limits.max_subgraph_depth {
            return DispatchResult::Failed(NodeExecutionFailure::permanent(
                "subgraph_depth",
                format!(
                    "subgraph depth {} reaches maximum {}",
                    depth, plan.value.graph.limits.max_subgraph_depth
                ),
            ));
        }

        let request = GraphRunRequest {
            context: Default::default(),
            run_id: None,
            thread_id: attempt.run.thread_id.clone(),
            parent_run_id: Some(attempt.run.run_id.clone()),
            parent_execution_id: Some(attempt.execution.execution_id.clone()),
            template: Some(TemplateRef {
                template_id: template_id.to_string(),
                version,
            }),
            candidate_test: None,
            graph: template.value.graph.clone(),
            inputs: attempt.execution.input.clone(),
        };
        let child = match self.create_run(request).await {
            Ok(child) => child,
            Err(error) => {
                return DispatchResult::Failed(NodeExecutionFailure::permanent(
                    "subgraph_create",
                    error.to_string(),
                ))
            }
        };
        if let Err(error) = self.store.link_child_runs(
            &attempt.run.run_id,
            &attempt.execution.execution_id,
            std::slice::from_ref(&child.run_id),
        ) {
            let _ = Box::pin(self.cancel(&child.run_id)).await;
            return DispatchResult::Failed(NodeExecutionFailure::permanent(
                "subgraph_lineage_link",
                error.to_string(),
            ));
        }
        enum ChildWait {
            Finished(Box<anyhow::Result<GraphRun>>),
            Cancelled,
            TimedOut,
        }
        let cancellation = self.cancellation_token(&attempt.run.run_id).await;
        let completion: Pin<Box<dyn Future<Output = anyhow::Result<GraphRun>> + Send + '_>> =
            Box::pin(self.run_to_completion(&child.run_id));
        let wait = if let Some(timeout_ms) = attempt.node.timeout_ms {
            tokio::select! {
                _ = cancellation.cancelled() => ChildWait::Cancelled,
                result = tokio::time::timeout(Duration::from_millis(timeout_ms), completion) => {
                    match result {
                        Ok(result) => ChildWait::Finished(Box::new(result)),
                        Err(_) => ChildWait::TimedOut,
                    }
                }
            }
        } else {
            tokio::select! {
                _ = cancellation.cancelled() => ChildWait::Cancelled,
                result = completion => ChildWait::Finished(Box::new(result)),
            }
        };
        let child_result = match wait {
            ChildWait::Finished(result) => *result,
            ChildWait::Cancelled => {
                if let Err(error) = Box::pin(self.cancel(&child.run_id)).await {
                    tracing::warn!(
                        parent_run_id = %attempt.run.run_id,
                        child_run_id = %child.run_id,
                        "failed to cancel newly-created child graph: {error}"
                    );
                }
                return DispatchResult::Failed(cancelled_failure(attempt.node.effect_class));
            }
            ChildWait::TimedOut => {
                if let Err(error) = Box::pin(self.cancel(&child.run_id)).await {
                    tracing::warn!(
                        parent_run_id = %attempt.run.run_id,
                        child_run_id = %child.run_id,
                        "failed to cancel timed-out child graph: {error}"
                    );
                }
                return DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                    "subgraph_timeout_effect_unknown",
                    format!(
                        "child graph {} exceeded its {} ms timeout; nested effects may have \
                         occurred",
                        child.run_id,
                        attempt.node.timeout_ms.unwrap_or_default()
                    ),
                ));
            }
        };
        match child_result {
            Ok(completed) if completed.status == GraphRunStatus::Completed => {
                let active = match self
                    .store
                    .get_plan(&completed.run_id, completed.active_plan_revision)
                {
                    Ok(Some(plan)) => plan,
                    Ok(None) => {
                        return DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                            "subgraph_plan_missing",
                            "completed child active plan is missing",
                        ))
                    }
                    Err(error) => {
                        return DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                            "subgraph_plan_read",
                            error.to_string(),
                        ))
                    }
                };
                let public_output = graph_output(&active.value.graph, &completed.state);
                match serde_json::to_vec(&public_output) {
                    Ok(encoded) if encoded.len() <= MAX_NODE_OUTPUT_BYTES => {
                        DispatchResult::Completed(NodeExecutionOutput {
                            context_sources: Vec::new(),
                            output: public_output,
                            external_receipt_id: Some(completed.run_id),
                        })
                    }
                    Ok(encoded) => DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                        "subgraph_output_too_large",
                        format!(
                            "child graph output is {} bytes; maximum is \
                             {MAX_NODE_OUTPUT_BYTES}",
                            encoded.len()
                        ),
                    )),
                    Err(error) => DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                        "subgraph_output_invalid",
                        error.to_string(),
                    )),
                }
            }
            Ok(child) if child.status == GraphRunStatus::EffectUnknown => {
                DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                    "subgraph_effect_unknown",
                    format!("child graph {} has an unknown effect", child.run_id),
                ))
            }
            Ok(child) => DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                "subgraph_incomplete",
                format!(
                    "child graph {} stopped with status {:?}",
                    child.run_id, child.status
                ),
            )),
            Err(error) => DispatchResult::Failed(NodeExecutionFailure::effect_unknown(
                "subgraph_failed",
                format!(
                    "child graph {} began execution but its final outcome could not be committed: \
                     {error}",
                    child.run_id
                ),
            )),
        }
    }

    fn finish_success(
        &self,
        stored: Stored<GraphRun>,
        attempt: &StartedAttempt,
        output: NodeExecutionOutput,
        approval: Option<bool>,
        effect_resolved: bool,
    ) -> anyhow::Result<GraphRun> {
        let encoded_output = match serde_json::to_vec(&output.output) {
            Ok(encoded) => encoded,
            Err(error) => {
                return self.finish_failure(
                    stored,
                    attempt,
                    post_dispatch_graph_failure(attempt.node.effect_class, "invalid_output", error),
                )
            }
        };
        if encoded_output.len() > MAX_NODE_OUTPUT_BYTES {
            return self.finish_failure(
                stored,
                attempt,
                post_dispatch_graph_failure(
                    attempt.node.effect_class,
                    "output_too_large",
                    anyhow::anyhow!(
                        "node output is {} bytes; maximum is {MAX_NODE_OUTPUT_BYTES}",
                        encoded_output.len()
                    ),
                ),
            );
        }
        let execution_stored = self
            .store
            .get_node_execution(&stored.value.run_id, &attempt.execution.execution_id)?
            .ok_or_else(|| anyhow::anyhow!("node execution disappeared during completion"))?;
        let plan = self.active_plan(&stored.value)?;
        let stored_revision = stored.revision;
        // Build a successful checkpoint against a staged copy. If any
        // post-dispatch graph validation fails, `finish_failure` must receive
        // the original durable run. Otherwise a failed attempt could publish
        // the output/state mutations that were only being validated here.
        let original_run = stored.value;
        let mut run = original_run.clone();
        let previous_state = run.state.clone();
        let record_result = if let Some(expansion) = execution_stored.value.expansion.as_ref() {
            record_expanded_node_output(
                &mut run.state,
                &attempt.node,
                expansion.index,
                expansion.total,
                &output.output,
            )
        } else {
            record_node_output(&mut run.state, &attempt.node, &output.output)
        };
        if let Err(error) = record_result {
            return self.finish_failure(
                Stored {
                    value: original_run.clone(),
                    revision: stored_revision,
                },
                attempt,
                post_dispatch_graph_failure(
                    attempt.node.effect_class,
                    "output_record_failed",
                    error,
                ),
            );
        }
        if let Some(postcondition) = attempt.node.postcondition.as_ref() {
            let expansion_item = execution_stored
                .value
                .expansion
                .as_ref()
                .map(|work| (work.item_name.as_str(), &work.item));
            let context = BindingContext {
                inputs: &run.inputs,
                state: &run.state,
                expansion_item,
            };
            let matched = match evaluate_predicate(postcondition, &context) {
                Ok(matched) => matched,
                Err(error) => {
                    return self.finish_failure(
                        Stored {
                            value: original_run.clone(),
                            revision: stored_revision,
                        },
                        attempt,
                        post_dispatch_graph_failure(
                            attempt.node.effect_class,
                            "postcondition_evaluation_failed",
                            error,
                        ),
                    )
                }
            };
            if !matched {
                let failure = if attempt.node.effect_class.is_write() {
                    NodeExecutionFailure::effect_unknown(
                        "postcondition_failed_after_effect",
                        format!(
                            "postcondition failed for node '{}' after its write was dispatched",
                            attempt.node.node_id
                        ),
                    )
                } else {
                    NodeExecutionFailure::permanent(
                        "postcondition_failed",
                        format!("postcondition failed for node '{}'", attempt.node.node_id),
                    )
                };
                return self.finish_failure(
                    Stored {
                        value: original_run.clone(),
                        revision: stored_revision,
                    },
                    attempt,
                    failure,
                );
            }
        }
        let expansion_remaining = execution_stored.value.expansion.is_some()
            && has_expansion_work(&run.state, &attempt.node.node_id);
        let mut decisions = Map::new();
        let mut skipped = Vec::new();
        let executions = self.store.list_node_executions(&run.run_id)?;
        let mut completed = completed_node_ids(&executions, &run.state, run.active_plan_revision);
        if expansion_remaining {
            push_ready(&mut run.ready_node_ids, attempt.node.node_id.clone());
        } else {
            decisions = match record_edge_decisions(
                &plan.value.graph,
                &attempt.node.node_id,
                &run.inputs,
                &mut run.state,
                EdgeOutcome::Success { approval },
            ) {
                Ok(decisions) => decisions,
                Err(error) => {
                    return self.finish_failure(
                        Stored {
                            value: original_run.clone(),
                            revision: stored_revision,
                        },
                        attempt,
                        post_dispatch_graph_failure(
                            attempt.node.effect_class,
                            "edge_evaluation_failed",
                            error,
                        ),
                    )
                }
            };
            if matches!(attempt.node.kind, NodeKind::Expand { .. }) {
                let vacuous = match enqueue_expansion_targets(
                    &plan.value.graph,
                    &attempt.node,
                    &output.output,
                    &run.inputs,
                    &mut decisions,
                    &mut run.state,
                ) {
                    Ok(vacuous) => vacuous,
                    Err(error) => {
                        return self.finish_failure(
                            Stored {
                                value: original_run.clone(),
                                revision: stored_revision,
                            },
                            attempt,
                            post_dispatch_graph_failure(
                                attempt.node.effect_class,
                                "expansion_enqueue_failed",
                                error,
                            ),
                        )
                    }
                };
                completed.extend(vacuous.iter().cloned());
                skipped.extend(vacuous);
            }
            completed.insert(attempt.node.node_id.clone());
            skipped.extend(propagate_skips(
                &plan.value.graph,
                &mut run.state,
                &completed,
            )?);
            let ready = compute_ready(
                &plan.value.graph,
                &run.state,
                &completed,
                &run.ready_node_ids,
            );
            for node_id in ready {
                push_ready(&mut run.ready_node_ids, node_id);
            }
        }
        if let Err(error) = ensure_run_state_bound(&run.state) {
            return self.finish_failure(
                Stored {
                    value: original_run,
                    revision: stored_revision,
                },
                attempt,
                post_dispatch_graph_failure(
                    attempt.node.effect_class,
                    "run_state_too_large",
                    error,
                ),
            );
        }
        run.running_node_id = None;
        run.status = GraphRunStatus::Running;
        run.suspension = None;
        run.error = None;
        run.updated_at_ts = now_u64();
        if run.state != previous_state {
            run.state_revision = run.state_revision.saturating_add(1);
        }

        let mut execution = execution_stored.value;
        execution.status = NodeExecutionStatus::Succeeded;
        execution.output_hash = Some(stable_hash(&output.output)?);
        execution.output = Some(output.output.clone());
        execution.state_revision_written = Some(run.state_revision);
        execution.completed_at_ts = Some(run.updated_at_ts);
        execution.error_code = None;
        execution.error = None;

        let effect = if let Some(effect_key) = execution.effect_key.as_deref() {
            let stored_effect = self
                .store
                .get_effect(&run.run_id, effect_key)?
                .ok_or_else(|| anyhow::anyhow!("prepared effect receipt is missing"))?;
            let mut receipt = stored_effect.value;
            receipt.status = EffectReceiptStatus::Committed;
            receipt.external_receipt_id = output.external_receipt_id;
            receipt.result_hash = execution.output_hash.clone();
            receipt.committed_at_ts = Some(run.updated_at_ts);
            Some(CasWrite::update(receipt, stored_effect.revision))
        } else {
            None
        };

        let mut specs = Vec::new();
        if effect_resolved {
            specs.push(EventSpec::node(
                RunEventKind::EffectResolved,
                &execution.execution_id,
                json!({"committed": true}),
            ));
        }
        if effect.is_some() {
            specs.push(EventSpec::node(
                RunEventKind::EffectCommitted,
                &execution.execution_id,
                json!({"effectKey": execution.effect_key}),
            ));
        }
        if approval.is_some() {
            specs.push(EventSpec::node(
                RunEventKind::ApprovalResolved,
                &execution.execution_id,
                json!({"approved": approval}),
            ));
        }
        specs.push(EventSpec::node(
            RunEventKind::NodeSucceeded,
            &execution.execution_id,
            json!({
                "nodeId": execution.node_id,
                "outputHash": execution.output_hash,
                "edgeDecisions": decisions,
            }),
        ));
        for node_id in skipped {
            specs.push(EventSpec::run(
                RunEventKind::NodeSkipped,
                json!({"nodeId": node_id}),
            ));
        }
        for node_id in &run.ready_node_ids {
            specs.push(EventSpec::run(
                RunEventKind::NodeReady,
                json!({"nodeId": node_id}),
            ));
        }

        let assess_evidence = self.failed_run_has_replan_budget(&run)?
            && matches!(
                attempt.node.kind,
                NodeKind::Tool { .. }
                    | NodeKind::RestrictedAgent { .. }
                    | NodeKind::OpaqueLegacy { .. }
            );
        if assess_evidence {
            run.context.pending_evidence = Some(execution.execution_id.clone());
        }
        if run.ready_node_ids.is_empty() {
            if completed_terminal(&plan.value.graph, &completed) {
                run.completed_at_ts = Some(run.updated_at_ts);
                match self.validate_template_completion(&run, &plan.value.graph) {
                    Ok(()) => {
                        if assess_evidence || run.context.pending_change.is_some() {
                            run.context.pending_evidence = Some(execution.execution_id.clone());
                            run.completed_at_ts = None;
                        } else {
                            run.status = GraphRunStatus::Completed;
                            specs.push(EventSpec::run(
                                RunEventKind::RunCompleted,
                                json!({"terminalNodeId": attempt.node.node_id}),
                            ));
                        }
                    }
                    Err(error) => {
                        run.status = GraphRunStatus::Failed;
                        run.error = Some(error.to_string());
                        specs.push(EventSpec::run(
                            RunEventKind::RunFailed,
                            json!({"error": run.error, "reason": "templateContract"}),
                        ));
                    }
                }
            } else {
                run.status = GraphRunStatus::Failed;
                run.error = Some("graph reached a dead end before a terminal node".to_string());
                run.completed_at_ts = Some(run.updated_at_ts);
                specs.push(EventSpec::run(
                    RunEventKind::RunFailed,
                    json!({"error": run.error}),
                ));
            }
        } else if approval.is_some() {
            specs.push(EventSpec::run(RunEventKind::RunResumed, json!({})));
        }

        let events = append_events(&mut run, specs)?;
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored_revision),
                CasWrite::update(execution, execution_stored.revision),
                effect,
                events,
            )?
            .value)
    }

    fn finish_failure(
        &self,
        stored: Stored<GraphRun>,
        attempt: &StartedAttempt,
        failure: NodeExecutionFailure,
    ) -> anyhow::Result<GraphRun> {
        let execution_stored = self
            .store
            .get_node_execution(&stored.value.run_id, &attempt.execution.execution_id)?
            .ok_or_else(|| anyhow::anyhow!("node execution disappeared during failure"))?;
        let plan = self.active_plan(&stored.value)?;
        let mut run = stored.value;
        let mut execution = execution_stored.value;
        execution.completed_at_ts = Some(now_u64());
        execution.error_code = Some(failure.code.clone());
        execution.error = Some(failure.message.clone());
        run.running_node_id = None;
        run.updated_at_ts = execution.completed_at_ts.unwrap_or_else(now_u64);
        run.error = Some(failure.message.clone());

        let effect = if let Some(effect_key) = execution.effect_key.as_deref() {
            self.store.get_effect(&run.run_id, effect_key)?
        } else {
            None
        };
        let retry = failure.retryable
            && attempt.node.effect_class.is_retry_safe()
            && execution.attempt < attempt.node.retry_policy.max_attempts.max(1);
        let effect_outcome_unknown = failure.effect_unknown
            || (attempt.node.effect_class.is_write()
                && (failure.effect_may_have_started || attempt.prior_effect_uncertain)
                && !retry);

        if effect_outcome_unknown {
            execution.status = NodeExecutionStatus::EffectUnknown;
            run.status = GraphRunStatus::EffectUnknown;
            run.suspension = Some(GraphSuspension {
                reason: GraphSuspensionReason::EffectUnknown,
                node_id: execution.node_id.clone(),
                execution_id: Some(execution.execution_id.clone()),
                payload: json!({
                    "code": failure.code,
                    "message": failure.message,
                    "effectKey": execution.effect_key,
                }),
            });
            let effect = effect.map(|stored| {
                let mut receipt = stored.value;
                receipt.status = EffectReceiptStatus::Unknown;
                CasWrite::update(receipt, stored.revision)
            });
            let events = append_events(
                &mut run,
                vec![
                    EventSpec::node(
                        RunEventKind::EffectUnknown,
                        &execution.execution_id,
                        json!({"effectKey": execution.effect_key}),
                    ),
                    EventSpec::node(
                        RunEventKind::NodeFailed,
                        &execution.execution_id,
                        json!({"code": execution.error_code, "error": execution.error}),
                    ),
                    EventSpec::node(
                        RunEventKind::RunSuspended,
                        &execution.execution_id,
                        json!({"reason": "effectUnknown"}),
                    ),
                ],
            )?;
            return Ok(self
                .store
                .commit_checkpoint(
                    CasWrite::update(run, stored.revision),
                    CasWrite::update(execution, execution_stored.revision),
                    effect,
                    events,
                )?
                .value);
        }

        let suspension_reason = match failure.code.as_str() {
            "feature_unavailable" => Some(GraphSuspensionReason::FeatureUnavailable),
            "incompatible_tool" | "incompatible_tool_snapshot" | "effect_contract_mismatch" => {
                Some(GraphSuspensionReason::IncompatibleTool)
            }
            _ => None,
        };
        if let Some(reason) = suspension_reason {
            execution.status = NodeExecutionStatus::Suspended;
            run.status = GraphRunStatus::Suspended;
            run.running_node_id = Some(execution.node_id.clone());
            run.suspension = Some(GraphSuspension {
                reason,
                node_id: execution.node_id.clone(),
                execution_id: Some(execution.execution_id.clone()),
                payload: json!({
                    "code": failure.code,
                    "message": failure.message,
                }),
            });
            let events = append_events(
                &mut run,
                vec![
                    EventSpec::node(
                        RunEventKind::NodeSuspended,
                        &execution.execution_id,
                        json!({"code": execution.error_code}),
                    ),
                    EventSpec::node(
                        RunEventKind::RunSuspended,
                        &execution.execution_id,
                        json!({"reason": format!("{:?}", reason)}),
                    ),
                ],
            )?;
            let effect = effect.map(|stored| {
                let mut receipt = stored.value;
                if !failure.effect_may_have_started && !attempt.prior_effect_uncertain {
                    receipt.status = EffectReceiptStatus::NotCommitted;
                }
                CasWrite::update(receipt, stored.revision)
            });
            return Ok(self
                .store
                .commit_checkpoint(
                    CasWrite::update(run, stored.revision),
                    CasWrite::update(execution, execution_stored.revision),
                    effect,
                    events,
                )?
                .value);
        }

        execution.status = NodeExecutionStatus::Failed;
        let previous_state = run.state.clone();
        let mut specs = vec![EventSpec::node(
            RunEventKind::NodeFailed,
            &execution.execution_id,
            json!({
                "nodeId": execution.node_id,
                "code": execution.error_code,
                "error": execution.error,
                "retry": retry,
            }),
        )];
        if retry {
            run.status = GraphRunStatus::Running;
            run.error = None;
            if let Some(mut expansion) = execution.expansion.clone() {
                expansion.attempt = expansion.attempt.saturating_add(1);
                push_front_expansion_work(&mut run.state, &execution.node_id, expansion)?;
            }
            push_ready(&mut run.ready_node_ids, execution.node_id.clone());
            specs.push(EventSpec::run(
                RunEventKind::NodeReady,
                json!({"nodeId": execution.node_id, "retry": true}),
            ));
        } else {
            clear_expansion_work(&mut run.state, &execution.node_id);
            let decisions = record_edge_decisions(
                &plan.value.graph,
                &execution.node_id,
                &run.inputs,
                &mut run.state,
                EdgeOutcome::Failure(&failure.code),
            )?;
            let failure_handled = decisions
                .values()
                .any(|active| active == &Value::Bool(true));
            if !failure_handled {
                run.ready_node_ids.clear();
                run.status = GraphRunStatus::Failed;
                run.completed_at_ts = Some(run.updated_at_ts);
                specs.push(EventSpec::run(
                    RunEventKind::RunFailed,
                    json!({
                        "error": run.error,
                        "edgeDecisions": decisions,
                    }),
                ));
            } else {
                let executions = self.store.list_node_executions(&run.run_id)?;
                let mut completed =
                    completed_node_ids(&executions, &run.state, run.active_plan_revision);
                completed.insert(execution.node_id.clone());
                let skipped = propagate_skips(&plan.value.graph, &mut run.state, &completed)?;
                for node_id in skipped {
                    specs.push(EventSpec::run(
                        RunEventKind::NodeSkipped,
                        json!({"nodeId": node_id}),
                    ));
                }
                for node_id in compute_ready(
                    &plan.value.graph,
                    &run.state,
                    &completed,
                    &run.ready_node_ids,
                ) {
                    push_ready(&mut run.ready_node_ids, node_id.clone());
                    specs.push(EventSpec::run(
                        RunEventKind::NodeReady,
                        json!({"nodeId": node_id}),
                    ));
                }
                if run.ready_node_ids.is_empty() {
                    run.status = GraphRunStatus::Failed;
                    run.completed_at_ts = Some(run.updated_at_ts);
                    specs.push(EventSpec::run(
                        RunEventKind::RunFailed,
                        json!({
                            "error": run.error,
                            "edgeDecisions": decisions,
                        }),
                    ));
                } else {
                    run.status = GraphRunStatus::Running;
                    run.error = None;
                }
            }
        }
        if run.state != previous_state {
            run.state_revision = run.state_revision.saturating_add(1);
        }
        let events = append_events(&mut run, specs)?;
        let effect = effect.map(|stored| {
            let mut receipt = stored.value;
            if !failure.effect_may_have_started && !attempt.prior_effect_uncertain {
                receipt.status = EffectReceiptStatus::NotCommitted;
            }
            CasWrite::update(receipt, stored.revision)
        });
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored.revision),
                CasWrite::update(execution, execution_stored.revision),
                effect,
                events,
            )?
            .value)
    }

    fn suspend_for_approval(
        &self,
        stored: Stored<GraphRun>,
        attempt: &StartedAttempt,
        prompt: String,
    ) -> anyhow::Result<GraphRun> {
        let node = self
            .store
            .get_node_execution(&stored.value.run_id, &attempt.execution.execution_id)?
            .ok_or_else(|| anyhow::anyhow!("approval node execution is missing"))?;
        let mut execution = node.value;
        execution.status = NodeExecutionStatus::Suspended;
        let mut run = stored.value;
        run.status = GraphRunStatus::Suspended;
        run.running_node_id = Some(execution.node_id.clone());
        run.suspension = Some(GraphSuspension {
            reason: GraphSuspensionReason::Approval,
            node_id: execution.node_id.clone(),
            execution_id: Some(execution.execution_id.clone()),
            payload: json!({"prompt": prompt}),
        });
        run.updated_at_ts = now_u64();
        let events = append_events(
            &mut run,
            vec![
                EventSpec::node(
                    RunEventKind::NodeSuspended,
                    &execution.execution_id,
                    json!({"reason": "approval", "prompt": prompt}),
                ),
                EventSpec::node(
                    RunEventKind::RunSuspended,
                    &execution.execution_id,
                    json!({"reason": "approval"}),
                ),
            ],
        )?;
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored.revision),
                CasWrite::update(execution, node.revision),
                None,
                events,
            )?
            .value)
    }

    fn cancel_running_node(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
    ) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        let mut execution = node.value;
        let effect_unknown = execution.effect_class.is_write();
        execution.status = if effect_unknown {
            NodeExecutionStatus::EffectUnknown
        } else {
            NodeExecutionStatus::Interrupted
        };
        execution.completed_at_ts = Some(now_u64());
        execution.error_code = Some("cancelled".to_string());
        execution.error = Some("cancelled by user".to_string());
        run.running_node_id = None;
        run.updated_at_ts = execution.completed_at_ts.unwrap_or_else(now_u64);
        run.error = execution.error.clone();
        let effect = if let Some(effect_key) = execution.effect_key.as_deref() {
            self.store.get_effect(&run.run_id, effect_key)?
        } else {
            None
        };
        let effect = effect.map(|stored| {
            let mut receipt = stored.value;
            receipt.status = EffectReceiptStatus::Unknown;
            CasWrite::update(receipt, stored.revision)
        });
        let specs = if effect_unknown {
            run.status = GraphRunStatus::EffectUnknown;
            run.suspension = Some(GraphSuspension {
                reason: GraphSuspensionReason::EffectUnknown,
                node_id: execution.node_id.clone(),
                execution_id: Some(execution.execution_id.clone()),
                payload: json!({"reason": "cancelled while effect was in flight"}),
            });
            vec![
                EventSpec::node(
                    RunEventKind::EffectUnknown,
                    &execution.execution_id,
                    json!({"effectKey": execution.effect_key}),
                ),
                EventSpec::node(
                    RunEventKind::RunSuspended,
                    &execution.execution_id,
                    json!({"reason": "effectUnknown"}),
                ),
            ]
        } else {
            run.status = GraphRunStatus::Cancelled;
            run.completed_at_ts = Some(run.updated_at_ts);
            vec![EventSpec::node(
                RunEventKind::RunCancelled,
                &execution.execution_id,
                json!({"reason": "user"}),
            )]
        };
        let events = append_events(&mut run, specs)?;
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored.revision),
                CasWrite::update(execution, node.revision),
                effect,
                events,
            )?
            .value)
    }

    fn unresolved_effect_execution(
        &self,
        run_id: &str,
    ) -> anyhow::Result<Option<(Stored<NodeExecution>, Stored<EffectReceipt>)>> {
        let mut unresolved = self
            .store
            .list_effects(run_id)?
            .into_iter()
            .filter(|effect| {
                matches!(
                    effect.value.status,
                    EffectReceiptStatus::Prepared | EffectReceiptStatus::Unknown
                )
            })
            .collect::<Vec<_>>();
        if unresolved.len() > 1 {
            anyhow::bail!(
                "graph run '{run_id}' has multiple unresolved effect receipts; resolve them before \
                 cancellation"
            );
        }
        let Some(receipt) = unresolved.pop() else {
            return Ok(None);
        };
        let execution = self
            .store
            .list_node_executions(run_id)?
            .into_iter()
            .rev()
            .find(|execution| {
                execution.value.effect_key.as_deref() == Some(receipt.value.effect_key.as_str())
                    && execution.value.effect_class.is_write()
                    && execution.value.status != NodeExecutionStatus::Succeeded
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unresolved effect receipt '{}' has no reconcilable node execution",
                    receipt.value.effect_key
                )
            })?;
        Ok(Some((execution, receipt)))
    }

    fn cancel_unresolved_effect(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
        receipt: Stored<EffectReceipt>,
    ) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        let mut execution = node.value;
        let previous_state = run.state.clone();
        run.ready_node_ids
            .retain(|ready| ready != &execution.node_id);
        if execution.expansion.is_some() && has_expansion_work(&run.state, &execution.node_id) {
            pop_expansion_work(&mut run.state, &execution.node_id)?;
        }
        if run.state != previous_state {
            run.state_revision = run.state_revision.saturating_add(1);
        }

        let now = now_u64();
        execution.status = NodeExecutionStatus::EffectUnknown;
        execution.completed_at_ts = Some(now);
        execution.error_code = Some("cancelled_unresolved_effect".to_string());
        execution.error =
            Some("cancelled while a previously prepared write effect remained unresolved".into());
        run.status = GraphRunStatus::EffectUnknown;
        run.running_node_id = None;
        run.completed_at_ts = None;
        run.updated_at_ts = now;
        run.error = execution.error.clone();
        run.suspension = Some(GraphSuspension {
            reason: GraphSuspensionReason::EffectUnknown,
            node_id: execution.node_id.clone(),
            execution_id: Some(execution.execution_id.clone()),
            payload: json!({"reason": "cancelledWithUnresolvedPreparedEffect"}),
        });
        let mut effect = receipt.value;
        effect.status = EffectReceiptStatus::Unknown;
        let events = append_events(
            &mut run,
            vec![
                EventSpec::node(
                    RunEventKind::EffectUnknown,
                    &execution.execution_id,
                    json!({"effectKey": execution.effect_key}),
                ),
                EventSpec::node(
                    RunEventKind::RunSuspended,
                    &execution.execution_id,
                    json!({"reason": "effectUnknown"}),
                ),
            ],
        )?;
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored.revision),
                CasWrite::update(execution, node.revision),
                Some(CasWrite::update(effect, receipt.revision)),
                events,
            )?
            .value)
    }

    fn mark_recovery_effect_unknown(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
    ) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        let mut execution = node.value;
        execution.status = NodeExecutionStatus::EffectUnknown;
        execution.completed_at_ts = Some(now_u64());
        execution.error_code = Some("restart_effect_unknown".to_string());
        execution.error =
            Some("process restarted while non-idempotent effect was in flight".into());
        run.status = GraphRunStatus::EffectUnknown;
        run.running_node_id = None;
        run.updated_at_ts = execution.completed_at_ts.unwrap_or_else(now_u64);
        run.error = execution.error.clone();
        run.suspension = Some(GraphSuspension {
            reason: GraphSuspensionReason::EffectUnknown,
            node_id: execution.node_id.clone(),
            execution_id: Some(execution.execution_id.clone()),
            payload: json!({"reason": "processRestart"}),
        });
        let effect = if let Some(effect_key) = execution.effect_key.as_deref() {
            self.store
                .get_effect(&run.run_id, effect_key)?
                .map(|stored| {
                    let mut receipt = stored.value;
                    receipt.status = EffectReceiptStatus::Unknown;
                    CasWrite::update(receipt, stored.revision)
                })
        } else {
            None
        };
        let events = append_events(
            &mut run,
            vec![
                EventSpec::node(
                    RunEventKind::EffectUnknown,
                    &execution.execution_id,
                    json!({"reason": "processRestart"}),
                ),
                EventSpec::node(
                    RunEventKind::RunSuspended,
                    &execution.execution_id,
                    json!({"reason": "effectUnknown"}),
                ),
            ],
        )?;
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored.revision),
                CasWrite::update(execution, node.revision),
                effect,
                events,
            )?
            .value)
    }

    fn fail_interrupted_replanning(&self, stored: Stored<GraphRun>) -> anyhow::Result<GraphRun> {
        self.fail_inconsistent_recovery(stored, "replanning was interrupted by process restart")
    }

    fn fail_inconsistent_recovery(
        &self,
        stored: Stored<GraphRun>,
        reason: &str,
    ) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        run.status = GraphRunStatus::Failed;
        run.running_node_id = None;
        run.error = Some(reason.to_string());
        run.updated_at_ts = now_u64();
        run.completed_at_ts = Some(run.updated_at_ts);
        let events = append_events(
            &mut run,
            vec![EventSpec::run(
                RunEventKind::RunFailed,
                json!({"reason": "restartRecovery", "error": reason}),
            )],
        )?;
        Ok(self
            .store
            .commit_run_events(CasWrite::update(run, stored.revision), events)?
            .value)
    }

    fn requeue_interrupted(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
    ) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        let mut execution = node.value;
        execution.status = NodeExecutionStatus::Interrupted;
        execution.completed_at_ts = Some(now_u64());
        execution.error_code = Some("process_restart".to_string());
        execution.error = Some("node interrupted by process restart".to_string());
        run.status = GraphRunStatus::Running;
        run.running_node_id = None;
        run.updated_at_ts = execution.completed_at_ts.unwrap_or_else(now_u64);
        run.error = None;
        if let Some(mut expansion) = execution.expansion.clone() {
            expansion.attempt = expansion.attempt.saturating_add(1);
            push_front_expansion_work(&mut run.state, &execution.node_id, expansion)?;
            run.state_revision = run.state_revision.saturating_add(1);
        }
        push_ready(&mut run.ready_node_ids, execution.node_id.clone());
        let events = append_events(
            &mut run,
            vec![
                EventSpec::node(
                    RunEventKind::NodeFailed,
                    &execution.execution_id,
                    json!({"code": "processRestart", "retry": true}),
                ),
                EventSpec::node(
                    RunEventKind::NodeReady,
                    &execution.execution_id,
                    json!({"nodeId": execution.node_id, "recovered": true}),
                ),
            ],
        )?;
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored.revision),
                CasWrite::update(execution, node.revision),
                None,
                events,
            )?
            .value)
    }

    fn latest_running_execution(
        &self,
        run_id: &str,
        node_id: &str,
    ) -> anyhow::Result<Option<Stored<NodeExecution>>> {
        Ok(self
            .store
            .list_node_executions(run_id)?
            .into_iter()
            .filter(|execution| {
                execution.value.node_id == node_id
                    && execution.value.status == NodeExecutionStatus::Running
            })
            .max_by_key(|execution| execution.value.attempt))
    }

    fn suspension_execution(
        &self,
        run_id: &str,
        suspension: &GraphSuspension,
        expected_status: NodeExecutionStatus,
    ) -> anyhow::Result<Option<Stored<NodeExecution>>> {
        if let Some(execution_id) = suspension.execution_id.as_deref() {
            let execution = self.store.get_node_execution(run_id, execution_id)?;
            if let Some(execution) = execution.as_ref() {
                if execution.value.node_id != suspension.node_id
                    || execution.value.status != expected_status
                {
                    anyhow::bail!(
                        "suspension execution '{}' does not match node '{}' and status {:?}",
                        execution_id,
                        suspension.node_id,
                        expected_status
                    );
                }
            }
            return Ok(execution);
        }

        let mut candidates =
            self.store
                .list_node_executions(run_id)?
                .into_iter()
                .filter(|execution| {
                    execution.value.node_id == suspension.node_id
                        && execution.value.status == expected_status
                });
        let candidate = candidates.next();
        if candidates.next().is_some() {
            anyhow::bail!(
                "legacy suspension for node '{}' is ambiguous across expansion attempts",
                suspension.node_id
            );
        }
        Ok(candidate)
    }

    fn active_plan(&self, run: &GraphRun) -> anyhow::Result<Stored<PlanRevision>> {
        self.store
            .get_plan(&run.run_id, run.active_plan_revision)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "active plan {} is missing for graph run {}",
                    run.active_plan_revision,
                    run.run_id
                )
            })
    }

    fn subgraph_depth(&self, run: &GraphRun) -> anyhow::Result<usize> {
        let mut depth = 0_usize;
        let mut parent = run.parent_run_id.clone();
        while let Some(run_id) = parent {
            depth = depth.saturating_add(1);
            parent = self
                .store
                .get_run(&run_id)?
                .ok_or_else(|| anyhow::anyhow!("parent graph run '{run_id}' is missing"))?
                .value
                .parent_run_id;
            if depth > 128 {
                anyhow::bail!("graph run parent lineage exceeds safety bound");
            }
        }
        Ok(depth)
    }

    fn validate_parent_lineage(
        &self,
        run_id: &str,
        parent_run_id: Option<&str>,
        parent_execution_id: Option<&str>,
        thread_id: &str,
    ) -> anyhow::Result<()> {
        match (parent_run_id, parent_execution_id) {
            (None, None) => {}
            (Some(parent_run_id), Some(parent_execution_id)) => {
                self.authorize_graph_control(parent_run_id)?;
                let execution = self
                    .store
                    .get_node_execution(parent_run_id, parent_execution_id)?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "parent node execution '{parent_execution_id}' does not exist in \
                             graph run '{parent_run_id}'"
                        )
                    })?;
                if execution.value.run_id != parent_run_id
                    || execution.value.status != NodeExecutionStatus::Running
                {
                    anyhow::bail!(
                        "parent node execution '{parent_execution_id}' is not a running attempt \
                         in graph run '{parent_run_id}'"
                    );
                }
            }
            (Some(_), None) => {
                anyhow::bail!(
                    "child graph run must identify the exact parent node execution that created it"
                );
            }
            (None, Some(_)) => {
                anyhow::bail!("root graph run cannot have a parent node execution");
            }
        }
        let mut depth = 0_usize;
        let mut parent = parent_run_id.map(str::to_string);
        let mut branch_child_run_id = run_id.to_string();
        while let Some(parent_id) = parent {
            if parent_id == run_id {
                anyhow::bail!("graph run parent lineage contains a cycle at '{run_id}'");
            }
            let stored = self
                .store
                .get_run(&parent_id)?
                .ok_or_else(|| anyhow::anyhow!("parent graph run '{parent_id}' does not exist"))?;
            let ancestor_active = matches!(
                stored.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running
            );
            let causal_continuation = stored.value.status == GraphRunStatus::EffectUnknown
                && self.effect_unknown_parent_links_child(&stored.value, &branch_child_run_id)?;
            if !ancestor_active && !causal_continuation {
                anyhow::bail!(
                    "parent graph run '{}' is not active (status {:?})",
                    stored.value.run_id,
                    stored.value.status
                );
            }
            if stored.value.thread_id != thread_id {
                anyhow::bail!(
                    "child graph thread '{}' does not match parent thread '{}'",
                    thread_id,
                    stored.value.thread_id
                );
            }
            branch_child_run_id = parent_id;
            parent = stored.value.parent_run_id;
            depth = depth.saturating_add(1);
            if depth > 128 {
                anyhow::bail!("graph run parent lineage exceeds safety bound");
            }
        }
        Ok(())
    }

    fn ensure_operator_lineage(&self, run: &GraphRun) -> anyhow::Result<()> {
        let mut parent = run.parent_run_id.clone();
        let mut branch_child_run_id = run.run_id.clone();
        let mut depth = 0_usize;
        while let Some(parent_run_id) = parent {
            let ancestor = self
                .store
                .get_run(&parent_run_id)?
                .ok_or_else(|| anyhow::anyhow!("ancestor graph run '{parent_run_id}' is missing"))?
                .value;
            let ancestor_active = matches!(
                ancestor.status,
                GraphRunStatus::Planned | GraphRunStatus::Running
            );
            let causal_continuation = ancestor.status == GraphRunStatus::EffectUnknown
                && self.effect_unknown_parent_links_child(&ancestor, &branch_child_run_id)?;
            if !ancestor_active && !causal_continuation {
                anyhow::bail!(
                    "cannot operate on child graph '{}' while ancestor '{}' has status {:?}",
                    run.run_id,
                    ancestor.run_id,
                    ancestor.status
                );
            }
            branch_child_run_id = parent_run_id;
            parent = ancestor.parent_run_id;
            depth = depth.saturating_add(1);
            if depth > 128 {
                anyhow::bail!("graph run parent lineage exceeds safety bound");
            }
        }
        Ok(())
    }

    fn effect_unknown_parent_links_child(
        &self,
        parent: &GraphRun,
        child_run_id: &str,
    ) -> anyhow::Result<bool> {
        let Some(suspension) = parent.suspension.as_ref() else {
            return Ok(false);
        };
        if suspension.reason != GraphSuspensionReason::EffectUnknown {
            return Ok(false);
        }
        if let Some(execution_id) = suspension.execution_id.as_deref() {
            let Some(child) = self.store.get_run(child_run_id)? else {
                return Ok(false);
            };
            if child.value.parent_execution_id.is_some() {
                return Ok(
                    child.value.parent_run_id.as_deref() == Some(parent.run_id.as_str())
                        && child.value.parent_execution_id.as_deref() == Some(execution_id),
                );
            }
            if let Some(execution) = self
                .store
                .get_node_execution(&parent.run_id, execution_id)?
            {
                if execution
                    .value
                    .child_run_ids
                    .iter()
                    .any(|linked| linked == child_run_id)
                {
                    return Ok(true);
                }
            }
        }
        let direct_children = self
            .store
            .list_runs(usize::MAX)?
            .into_iter()
            .filter(|run| run.value.parent_run_id.as_deref() == Some(parent.run_id.as_str()))
            .map(|run| run.value.run_id)
            .collect::<Vec<_>>();
        Ok(direct_children.len() == 1 && direct_children[0] == child_run_id)
    }

    async fn prepare_descendants_for_effect_resolution(
        &self,
        run_id: &str,
        execution_id: &str,
        causal_child_run_ids: &[String],
        resolution: &EffectResolution,
    ) -> anyhow::Result<()> {
        let mut causal_roots = self
            .store
            .list_runs(usize::MAX)?
            .into_iter()
            .filter(|run| {
                run.value.parent_run_id.as_deref() == Some(run_id)
                    && run.value.parent_execution_id.as_deref() == Some(execution_id)
            })
            .map(|run| run.value.run_id)
            .collect::<Vec<_>>();
        // The child-side field is committed atomically with child creation.
        // `child_run_ids` is retained as a compatibility/inspection index.
        causal_roots.extend(causal_child_run_ids.iter().cloned());
        causal_roots.sort();
        causal_roots.dedup();
        let causal_roots = if causal_roots.is_empty() {
            let direct_children = self
                .store
                .list_runs(usize::MAX)?
                .into_iter()
                .filter(|run| run.value.parent_run_id.as_deref() == Some(run_id))
                .map(|run| run.value.run_id)
                .collect::<Vec<_>>();
            if direct_children.len() > 1 {
                anyhow::bail!(
                    "legacy effect suspension has ambiguous child graph lineage; inspect and \
                     resolve children explicitly"
                );
            }
            direct_children
        } else {
            causal_roots
        };
        let mut descendants = Vec::new();
        for root_run_id in causal_roots {
            let root = self
                .store
                .get_run(&root_run_id)?
                .ok_or_else(|| anyhow::anyhow!("causal child graph '{root_run_id}' is missing"))?
                .value;
            descendants.push(root);
            descendants.extend(self.descendant_runs(&root_run_id)?);
        }
        descendants.sort_by(|left, right| left.run_id.cmp(&right.run_id));
        descendants.dedup_by(|left, right| left.run_id == right.run_id);
        if descendants.iter().any(|run| {
            !matches!(
                run.status,
                GraphRunStatus::Completed | GraphRunStatus::Failed | GraphRunStatus::Cancelled
            )
        }) {
            anyhow::bail!(
                "close or resolve causal child graphs before resolving parent '{run_id}'"
            );
        }
        match resolution {
            EffectResolution::Committed { .. } => {}
            EffectResolution::NotCommitted { .. } => {
                for child in &descendants {
                    let has_unresolved_or_committed_effect = self
                        .store
                        .list_effects(&child.run_id)?
                        .into_iter()
                        .any(|effect| {
                            matches!(
                                effect.value.status,
                                EffectReceiptStatus::Prepared
                                    | EffectReceiptStatus::Committed
                                    | EffectReceiptStatus::Unknown
                            )
                        });
                    let has_succeeded_write = self
                        .store
                        .list_node_executions(&child.run_id)?
                        .into_iter()
                        .any(|execution| {
                            execution.value.status == NodeExecutionStatus::Succeeded
                                && execution.value.effect_class.is_write()
                        });
                    if has_unresolved_or_committed_effect || has_succeeded_write {
                        anyhow::bail!(
                            "descendant graph '{}' contains a committed or unresolved write; \
                             parent '{run_id}' cannot be marked not committed",
                            child.run_id
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn descendant_runs(&self, ancestor_run_id: &str) -> anyhow::Result<Vec<GraphRun>> {
        let runs = self.store.list_runs(usize::MAX)?;
        let parents = runs
            .iter()
            .map(|run| (run.value.run_id.clone(), run.value.parent_run_id.clone()))
            .collect::<HashMap<_, _>>();
        let mut descendants = Vec::new();
        for candidate in runs {
            let mut parent = candidate.value.parent_run_id.clone();
            let mut seen = HashSet::new();
            let mut depth = 0_usize;
            while let Some(parent_run_id) = parent {
                if parent_run_id == ancestor_run_id {
                    descendants.push(candidate.value);
                    break;
                }
                if !seen.insert(parent_run_id.clone()) || depth >= 128 {
                    break;
                }
                parent = parents.get(&parent_run_id).cloned().flatten();
                depth = depth.saturating_add(1);
            }
        }
        Ok(descendants)
    }

    fn validate_template_request(&self, request: &GraphRunRequest) -> anyhow::Result<()> {
        if request.template.is_some() && request.candidate_test.is_some() {
            anyhow::bail!("graph run cannot be both a template run and a candidate test run");
        }
        let Some(template_ref) = request.template.as_ref() else {
            return Ok(());
        };
        let stored = self
            .store
            .get_template_version(&template_ref.template_id, template_ref.version)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "workflow template '{}@{}' does not exist",
                    template_ref.template_id,
                    template_ref.version
                )
            })?;
        let template = stored.value;
        let current_hash = template_content_hash(&template)?;
        if current_hash != template.content_hash {
            anyhow::bail!(
                "workflow template '{}@{}' failed its content hash",
                template_ref.template_id,
                template_ref.version
            );
        }
        if self
            .store
            .get_alias(&template_ref.template_id)?
            .is_some_and(|alias| {
                alias
                    .value
                    .disabled_versions
                    .contains(&template_ref.version)
            })
        {
            anyhow::bail!(
                "workflow template '{}@{}' is disabled",
                template_ref.template_id,
                template_ref.version
            );
        }
        if request.graph != template.graph {
            anyhow::bail!(
                "workflow template '{}@{}' graph does not match its immutable version",
                template_ref.template_id,
                template_ref.version
            );
        }
        validate_schema_instance("template input", &template.input_schema, &request.inputs)
    }

    fn validate_candidate_test_request(&self, request: &GraphRunRequest) -> anyhow::Result<()> {
        let Some(candidate_ref) = request.candidate_test.as_ref() else {
            return Ok(());
        };
        if request.parent_run_id.is_some() || request.parent_execution_id.is_some() {
            anyhow::bail!("candidate test run must be a root graph run");
        }
        if candidate_ref.candidate_id.trim().is_empty() || candidate_ref.revision == 0 {
            anyhow::bail!("candidate test provenance is incomplete");
        }
        let stored = self
            .store
            .get_candidate(&candidate_ref.candidate_id)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "workflow candidate '{}' does not exist",
                    candidate_ref.candidate_id
                )
            })?;
        if stored.revision != candidate_ref.revision
            || stored.value.revision != candidate_ref.revision
        {
            anyhow::bail!(
                "workflow candidate '{}' revision changed before test-run creation",
                candidate_ref.candidate_id
            );
        }
        if stored.value.status == super::model::TemplateCandidateStatus::Promoted {
            anyhow::bail!(
                "workflow candidate '{}' is already promoted",
                candidate_ref.candidate_id
            );
        }
        let current_hash = candidate_content_hash(&stored.value)?;
        if current_hash != candidate_ref.content_hash {
            anyhow::bail!(
                "workflow candidate '{}' content changed before test-run creation",
                candidate_ref.candidate_id
            );
        }
        if request.graph != stored.value.proposed_graph {
            anyhow::bail!(
                "workflow candidate '{}' graph does not match its current revision",
                candidate_ref.candidate_id
            );
        }
        validate_schema_instance(
            "candidate input",
            &stored.value.input_schema,
            &request.inputs,
        )
    }

    fn validate_template_completion(
        &self,
        run: &GraphRun,
        graph: &GraphDefinition,
    ) -> anyhow::Result<()> {
        let Some(template_ref) = run.template.as_ref() else {
            return Ok(());
        };
        let template = self
            .store
            .get_template_version(&template_ref.template_id, template_ref.version)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "workflow template '{}@{}' disappeared during execution",
                    template_ref.template_id,
                    template_ref.version
                )
            })?
            .value;
        let mut public_state = run.state.clone();
        if let Some(object) = public_state.as_object_mut() {
            object.remove("_graph");
        }
        validate_schema_instance("template state", &template.state_schema, &public_state)?;
        let output = graph_output(graph, &run.state);
        validate_schema_instance("template output", &template.output_schema, &output)
    }

    async fn validate_resolved_effect_output(
        &self,
        tool_snapshot_digest: &str,
        node: &super::model::GraphNode,
        output: &Value,
    ) -> anyhow::Result<()> {
        let encoded = serde_json::to_vec(output)?;
        if encoded.len() > super::runtime_executor::MAX_NODE_OUTPUT_BYTES {
            anyhow::bail!(
                "resolved effect output is {} bytes; maximum is {}",
                encoded.len(),
                super::runtime_executor::MAX_NODE_OUTPUT_BYTES
            );
        }
        match &node.kind {
            NodeKind::Tool {
                tool_name,
                tool_schema_hash,
            } => {
                let snapshot = self.capture_tool_snapshot().await?;
                anyhow::ensure!(
                    !tool_snapshot_digest.is_empty() && snapshot.digest == tool_snapshot_digest,
                    "cannot validate resolved effect output against a different tool snapshot"
                );
                let contract = snapshot
                    .contracts
                    .iter()
                    .find(|contract| contract.name == *tool_name)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "cannot validate resolved effect output: tool '{tool_name}' is missing"
                        )
                    })?;
                if let Some(expected) = tool_schema_hash.as_deref() {
                    if contract.schema_hash.as_deref() != Some(expected) {
                        anyhow::bail!(
                            "cannot validate resolved effect output: tool '{tool_name}' contract \
                             no longer matches pinned hash '{expected}'"
                        );
                    }
                }
                validate_schema_instance(
                    &format!("resolved output for tool '{tool_name}'"),
                    &contract.output_schema,
                    output,
                )
            }
            NodeKind::RestrictedAgent {
                output_schema: Some(schema),
                ..
            } => validate_schema_instance("resolved restricted-agent output", schema, output),
            NodeKind::RestrictedAgent {
                output_schema: None,
                ..
            } => Ok(()),
            NodeKind::Subgraph {
                template_id,
                version,
            } => {
                let template = self
                    .store
                    .get_template_version(template_id, *version)?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "cannot validate resolved effect output: subgraph template \
                             '{template_id}@{version}' is missing"
                        )
                    })?;
                validate_schema_instance(
                    "resolved subgraph output",
                    &template.value.output_schema,
                    output,
                )
            }
            NodeKind::OpaqueLegacy { .. }
            | NodeKind::Guard { .. }
            | NodeKind::Approval { .. }
            | NodeKind::Expand { .. }
            | NodeKind::Join { .. } => Ok(()),
        }
    }

    async fn run_lock(&self, run_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.run_locks.lock().await;
        locks
            .entry(run_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn drive_lock(&self, run_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.drive_locks.lock().await;
        locks
            .entry(run_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn cancel_child_runs(&self, child_run_ids: &[String]) -> anyhow::Result<()> {
        for child_run_id in child_run_ids {
            let Some(child) = self.store.get_run(child_run_id)? else {
                continue;
            };
            if !is_terminal(child.value.status) {
                Box::pin(self.cancel(child_run_id)).await?;
            }
        }
        Ok(())
    }

    async fn cancellation_token(&self, run_id: &str) -> CancellationToken {
        let mut tokens = self.cancellation.lock().await;
        tokens
            .entry(run_id.to_string())
            .or_insert_with(CancellationToken::new)
            .clone()
    }

    async fn replace_cancellation_token(&self, run_id: &str) {
        self.cancellation
            .lock()
            .await
            .insert(run_id.to_string(), CancellationToken::new());
    }

    async fn release_run_handles(&self, run_id: &str) {
        self.cancellation.lock().await.remove(run_id);
        self.run_locks.lock().await.remove(run_id);
        self.drive_locks.lock().await.remove(run_id);
    }
}

struct DriverActivity {
    active: Arc<AtomicUsize>,
    idle: Arc<Notify>,
}

impl Drop for DriverActivity {
    fn drop(&mut self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle.notify_waiters();
        }
    }
}

#[derive(Clone)]
struct StartedAttempt {
    run: GraphRun,
    node: super::model::GraphNode,
    execution: NodeExecution,
    idempotency_key: Option<String>,
    preflight_failure: Option<NodeExecutionFailure>,
    /// An earlier attempt with this stable effect key crossed the durable
    /// prepare boundary and has not been proven committed or not committed.
    prior_effect_uncertain: bool,
}

enum DispatchResult {
    Completed(NodeExecutionOutput),
    Failed(NodeExecutionFailure),
    ApprovalRequired(String),
}

enum EdgeOutcome<'a> {
    Success { approval: Option<bool> },
    Failure(&'a str),
}

struct EventSpec {
    kind: RunEventKind,
    node_execution_id: Option<String>,
    payload: Value,
}

impl EventSpec {
    fn run(kind: RunEventKind, payload: Value) -> Self {
        Self {
            kind,
            node_execution_id: None,
            payload,
        }
    }

    fn node(kind: RunEventKind, execution_id: &str, payload: Value) -> Self {
        Self {
            kind,
            node_execution_id: Some(execution_id.to_string()),
            payload,
        }
    }
}

fn append_events(run: &mut GraphRun, specs: Vec<EventSpec>) -> anyhow::Result<Vec<RunEvent>> {
    let now = now_u64();
    let mut events = Vec::with_capacity(specs.len());
    for spec in specs {
        let sequence = run.next_event_seq;
        run.next_event_seq = run
            .next_event_seq
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("graph event sequence overflow"))?;
        events.push(RunEvent {
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run.run_id.clone(),
            sequence,
            plan_revision: run.active_plan_revision,
            state_revision: run.state_revision,
            kind: spec.kind,
            node_execution_id: spec.node_execution_id,
            payload: spec.payload,
            created_at_ts: now,
        });
    }
    Ok(events)
}

fn graph_node<'a>(
    graph: &'a GraphDefinition,
    node_id: &str,
) -> anyhow::Result<&'a super::model::GraphNode> {
    graph
        .nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .ok_or_else(|| anyhow::anyhow!("graph node '{node_id}' is missing"))
}

fn execution_id(
    run_id: &str,
    revision: u32,
    node_id: &str,
    expansion_index: Option<usize>,
    attempt: u32,
) -> String {
    match expansion_index {
        Some(index) => format!("{run_id}:{revision}:{node_id}:item-{index}:{attempt}"),
        None => format!("{run_id}:{revision}:{node_id}:{attempt}"),
    }
}

fn value_to_idempotency_key(value: Value) -> anyhow::Result<String> {
    match value {
        Value::String(value) if !value.is_empty() && value.len() <= 4_096 => Ok(value),
        Value::Number(value) => Ok(value.to_string()),
        Value::Bool(value) => Ok(value.to_string()),
        Value::String(_) | Value::Null | Value::Array(_) | Value::Object(_) => {
            anyhow::bail!(
                "idempotency key must resolve to a non-empty scalar of at most 4096 bytes"
            )
        }
    }
}

fn scoped_idempotency_key(effect_key: &str, business_key: &str) -> String {
    let material = format!("{effect_key}\0{business_key}");
    blake3::hash(material.as_bytes()).to_hex().to_string()
}

fn ensure_run_state_bound(state: &Value) -> anyhow::Result<()> {
    let encoded = serde_json::to_vec(state)?;
    if encoded.len() > MAX_RUN_STATE_BYTES {
        anyhow::bail!(
            "durable graph state is {} bytes; maximum is {MAX_RUN_STATE_BYTES}",
            encoded.len()
        );
    }
    Ok(())
}

fn expansion_queues_mut(state: &mut Value) -> &mut Map<String, Value> {
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let graph = ensure_object(graph);
    let queues = graph
        .entry("expansionQueues".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(queues)
}

fn peek_expansion_work(state: &Value, node_id: &str) -> anyhow::Result<Option<ExpansionExecution>> {
    state
        .get("_graph")
        .and_then(|graph| graph.get("expansionQueues"))
        .and_then(|queues| queues.get(node_id))
        .and_then(Value::as_array)
        .and_then(|queue| queue.first())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(Into::into)
}

fn pop_expansion_work(
    state: &mut Value,
    node_id: &str,
) -> anyhow::Result<Option<ExpansionExecution>> {
    let queues = expansion_queues_mut(state);
    let Some(queue) = queues.get_mut(node_id).and_then(Value::as_array_mut) else {
        return Ok(None);
    };
    if queue.is_empty() {
        queues.remove(node_id);
        return Ok(None);
    }
    let value = queue.remove(0);
    if queue.is_empty() {
        queues.remove(node_id);
    }
    Ok(Some(serde_json::from_value(value)?))
}

fn push_front_expansion_work(
    state: &mut Value,
    node_id: &str,
    work: ExpansionExecution,
) -> anyhow::Result<()> {
    let queues = expansion_queues_mut(state);
    let queue = queues
        .entry(node_id.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let queue = queue
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("expansion queue for '{node_id}' is corrupt"))?;
    queue.insert(0, serde_json::to_value(work)?);
    Ok(())
}

fn has_expansion_work(state: &Value, node_id: &str) -> bool {
    state
        .get("_graph")
        .and_then(|graph| graph.get("expansionQueues"))
        .and_then(|queues| queues.get(node_id))
        .and_then(Value::as_array)
        .is_some_and(|queue| !queue.is_empty())
}

fn clear_expansion_work(state: &mut Value, node_id: &str) {
    expansion_queues_mut(state).remove(node_id);
}

fn same_expansion(left: Option<&ExpansionExecution>, right: Option<&ExpansionExecution>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.source_node_id == right.source_node_id
                && left.item_name == right.item_name
                && left.index == right.index
        }
        _ => false,
    }
}

fn enqueue_expansion_targets(
    graph: &GraphDefinition,
    source: &super::model::GraphNode,
    output: &Value,
    inputs: &Value,
    decisions: &mut Map<String, Value>,
    state: &mut Value,
) -> anyhow::Result<Vec<String>> {
    let NodeKind::Expand { item_name, .. } = &source.kind else {
        return Ok(Vec::new());
    };
    let items = output
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("expand output is missing its items array"))?;
    let mut vacuous = Vec::new();
    for edge in graph
        .edges
        .iter()
        .filter(|edge| edge.from_node_id == source.node_id)
    {
        if decisions.get(&edge.edge_id).and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let target = graph_node(graph, &edge.to_node_id)?;
        let consumes_item = target.input_bindings.iter().any(|binding| {
            matches!(
                &binding.value,
                super::model::ValueBinding::ExpansionItem {
                    item_name: binding_name,
                    ..
                } if binding_name == item_name
            )
        });
        if !consumes_item {
            continue;
        }
        if items.is_empty() {
            record_node_output(state, target, &Value::Array(Vec::new()))?;
            mark_vacuously_completed(state, &target.node_id);
            vacuous.push(target.node_id.clone());
            record_edge_decisions(
                graph,
                &target.node_id,
                inputs,
                state,
                EdgeOutcome::Success { approval: None },
            )?;
            continue;
        }
        let queue = expansion_queues_mut(state)
            .entry(target.node_id.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let queue = queue.as_array_mut().ok_or_else(|| {
            anyhow::anyhow!("expansion queue for target '{}' is corrupt", target.node_id)
        })?;
        for (index, item) in items.iter().enumerate() {
            queue.push(serde_json::to_value(ExpansionExecution {
                source_node_id: source.node_id.clone(),
                item_name: item_name.clone(),
                index,
                total: items.len(),
                item: item.clone(),
                attempt: 1,
            })?);
        }
    }
    Ok(vacuous)
}

fn record_edge_decisions(
    graph: &GraphDefinition,
    source_node_id: &str,
    inputs: &Value,
    state: &mut Value,
    outcome: EdgeOutcome<'_>,
) -> anyhow::Result<Map<String, Value>> {
    let context = BindingContext {
        inputs,
        state,
        expansion_item: None,
    };
    let mut decisions = Map::new();
    for edge in graph
        .edges
        .iter()
        .filter(|edge| edge.from_node_id == source_node_id)
    {
        let active = match (&outcome, &edge.when) {
            (EdgeOutcome::Success { .. }, EdgeWhen::Always) => true,
            (EdgeOutcome::Success { .. }, EdgeWhen::Predicate { predicate }) => {
                evaluate_predicate(predicate, &context)?
            }
            (
                EdgeOutcome::Success {
                    approval: Some(actual),
                },
                EdgeWhen::OnApproval { approved },
            ) => actual == approved,
            (EdgeOutcome::Failure(actual), EdgeWhen::OnFailure { error_codes }) => {
                error_codes.is_empty() || error_codes.iter().any(|code| code == actual)
            }
            _ => false,
        };
        decisions.insert(edge.edge_id.clone(), Value::Bool(active));
    }
    let decision_store = edge_decisions_mut(state);
    for (edge_id, active) in &decisions {
        decision_store.insert(edge_id.clone(), active.clone());
    }
    Ok(decisions)
}

fn propagate_skips(
    graph: &GraphDefinition,
    state: &mut Value,
    completed: &HashSet<String>,
) -> anyhow::Result<Vec<String>> {
    let mut skipped = skipped_nodes(state);
    let before = skipped.clone();
    loop {
        let mut changed = false;
        for node in &graph.nodes {
            if node.node_id == graph.entry_node_id
                || completed.contains(&node.node_id)
                || skipped.contains(&node.node_id)
            {
                continue;
            }
            let incoming = graph
                .edges
                .iter()
                .filter(|edge| edge.to_node_id == node.node_id)
                .collect::<Vec<_>>();
            if incoming.is_empty() {
                continue;
            }
            let all_decided_inactive = incoming
                .iter()
                .all(|edge| edge_decision(state, &edge.edge_id).is_some_and(|active| !active));
            if !all_decided_inactive {
                continue;
            }
            skipped.insert(node.node_id.clone());
            for edge in graph
                .edges
                .iter()
                .filter(|edge| edge.from_node_id == node.node_id)
            {
                edge_decisions_mut(state).insert(edge.edge_id.clone(), Value::Bool(false));
            }
            changed = true;
        }
        if !changed {
            break;
        }
    }
    set_skipped_nodes(state, &skipped);
    let mut newly_skipped = skipped.difference(&before).cloned().collect::<Vec<_>>();
    newly_skipped.sort();
    Ok(newly_skipped)
}

fn compute_ready(
    graph: &GraphDefinition,
    state: &Value,
    completed: &HashSet<String>,
    current_ready: &[String],
) -> Vec<String> {
    let skipped = skipped_nodes(state);
    let mut ready = Vec::new();
    for node in &graph.nodes {
        if node.node_id == graph.entry_node_id
            || completed.contains(&node.node_id)
            || skipped.contains(&node.node_id)
            || current_ready.contains(&node.node_id)
        {
            continue;
        }
        let incoming = graph
            .edges
            .iter()
            .filter(|edge| edge.to_node_id == node.node_id)
            .collect::<Vec<_>>();
        if incoming.is_empty() {
            continue;
        }
        let decisions = incoming
            .iter()
            .map(|edge| edge_decision(state, &edge.edge_id))
            .collect::<Vec<_>>();
        let should_schedule = match node.kind {
            NodeKind::Join {
                mode: JoinMode::All,
            } => decisions.iter().all(Option::is_some) && decisions.contains(&Some(true)),
            NodeKind::Join {
                mode: JoinMode::Any,
            }
            | NodeKind::Tool { .. }
            | NodeKind::RestrictedAgent { .. }
            | NodeKind::Guard { .. }
            | NodeKind::Approval { .. }
            | NodeKind::Expand { .. }
            | NodeKind::Subgraph { .. }
            | NodeKind::OpaqueLegacy { .. } => decisions.contains(&Some(true)),
        };
        if should_schedule {
            ready.push(node.node_id.clone());
        }
    }
    ready
}

fn edge_decisions_mut(state: &mut Value) -> &mut Map<String, Value> {
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let graph = ensure_object(graph);
    let decisions = graph
        .entry("edgeDecisions".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(decisions)
}

fn edge_decision(state: &Value, edge_id: &str) -> Option<bool> {
    state
        .get("_graph")?
        .get("edgeDecisions")?
        .get(edge_id)?
        .as_bool()
}

fn skipped_nodes(state: &Value) -> HashSet<String> {
    state
        .get("_graph")
        .and_then(|value| value.get("skippedNodes"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn set_skipped_nodes(state: &mut Value, skipped: &HashSet<String>) {
    let mut values = skipped.iter().cloned().collect::<Vec<_>>();
    values.sort();
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(graph).insert("skippedNodes".to_string(), json!(values));
}

fn clear_graph_scheduler_state(state: &mut Value) {
    if let Some(object) = state.as_object_mut() {
        object.remove("_graph");
    }
}

fn post_dispatch_graph_failure(
    effect_class: EffectClass,
    code: impl Into<String>,
    error: impl std::fmt::Display,
) -> NodeExecutionFailure {
    let message = error.to_string();
    if effect_class.is_write() {
        NodeExecutionFailure::effect_unknown(code, message)
    } else {
        NodeExecutionFailure::permanent(code, message)
    }
}

fn ensure_object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value
        .as_object_mut()
        .expect("value was initialized as an object")
}

fn completed_node_ids(
    executions: &[Stored<NodeExecution>],
    state: &Value,
    plan_revision: u32,
) -> HashSet<String> {
    let mut completed = executions
        .iter()
        .filter(|execution| {
            execution.value.plan_revision == plan_revision
                && matches!(
                    execution.value.status,
                    NodeExecutionStatus::Succeeded
                        | NodeExecutionStatus::Failed
                        | NodeExecutionStatus::Skipped
                        | NodeExecutionStatus::EffectUnknown
                )
        })
        .map(|execution| execution.value.node_id.clone())
        .collect::<HashSet<_>>();
    completed.extend(vacuously_completed_nodes(state));
    completed.extend(
        state
            .pointer("/_graph/retainedNodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    completed
}

fn vacuously_completed_nodes(state: &Value) -> HashSet<String> {
    state
        .get("_graph")
        .and_then(|value| value.get("vacuouslyCompletedNodes"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn mark_vacuously_completed(state: &mut Value, node_id: &str) {
    let mut completed = vacuously_completed_nodes(state);
    completed.insert(node_id.to_string());
    let mut values = completed.into_iter().collect::<Vec<_>>();
    values.sort();
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(graph).insert("vacuouslyCompletedNodes".to_string(), json!(values));
}

fn completed_terminal(graph: &GraphDefinition, completed: &HashSet<String>) -> bool {
    graph
        .terminal_node_ids
        .iter()
        .any(|node_id| completed.contains(node_id))
}

fn graph_output(graph: &GraphDefinition, state: &Value) -> Value {
    let nodes = state.get("nodes").and_then(Value::as_object);
    if graph.terminal_node_ids.len() == 1 {
        return nodes
            .and_then(|nodes| nodes.get(&graph.terminal_node_ids[0]))
            .cloned()
            .unwrap_or(Value::Null);
    }

    let mut output = Map::new();
    for terminal_node_id in &graph.terminal_node_ids {
        if let Some(value) = nodes.and_then(|nodes| nodes.get(terminal_node_id)) {
            output.insert(terminal_node_id.clone(), value.clone());
        }
    }
    Value::Object(output)
}

fn validate_schema_instance(label: &str, schema: &Value, instance: &Value) -> anyhow::Result<()> {
    let validator = jsonschema::Validator::new(schema)
        .map_err(|error| anyhow::anyhow!("{label} schema is invalid: {error}"))?;
    if validator.validate(instance).is_err() {
        anyhow::bail!("{label} does not satisfy its JSON Schema");
    }
    Ok(())
}

fn push_ready(ready: &mut Vec<String>, node_id: String) {
    if !ready.contains(&node_id) {
        ready.push(node_id);
    }
}

fn cancelled_failure(effect_class: EffectClass) -> NodeExecutionFailure {
    if effect_class.is_write() {
        NodeExecutionFailure::effect_unknown(
            "cancelled_effect_unknown",
            "execution was cancelled while a write effect may have been in flight",
        )
    } else {
        NodeExecutionFailure::permanent("cancelled", "execution was cancelled")
    }
}

fn timeout_failure(effect_class: EffectClass) -> NodeExecutionFailure {
    if effect_class == EffectClass::NonIdempotentWrite {
        NodeExecutionFailure::effect_unknown(
            "timeout_effect_unknown",
            "execution timed out and the external effect cannot be proven absent",
        )
    } else {
        NodeExecutionFailure::transient("timeout", "node execution timed out")
    }
}

fn retry_backoff(policy: &super::model::RetryPolicy, attempt: u32) -> Duration {
    if attempt <= 1 || policy.initial_backoff_ms == 0 {
        return Duration::ZERO;
    }
    let exponent = attempt.saturating_sub(2).min(63);
    let multiplier = 1_u64.checked_shl(exponent).unwrap_or(u64::MAX);
    let delay_ms = policy.initial_backoff_ms.saturating_mul(multiplier);
    let maximum = policy
        .max_backoff_ms
        .unwrap_or(super::validator::MAX_RETRY_BACKOFF_MS);
    Duration::from_millis(delay_ms.min(maximum))
}

pub(super) fn is_terminal(status: GraphRunStatus) -> bool {
    matches!(
        status,
        GraphRunStatus::Completed
            | GraphRunStatus::Failed
            | GraphRunStatus::Cancelled
            | GraphRunStatus::EffectUnknown
    )
}

fn context_run(run: &GraphRun) -> crate::runtime::run::RunContext {
    crate::runtime::run::RunContext {
        run_id: run.run_id.clone(),
        thread_id: run.thread_id.clone(),
        parent_run_id: run.parent_run_id.clone(),
        step_id: 0,
        profile_id: run.profile_id.clone(),
        profile_revision: run.profile_revision,
        feature_digest: run.feature_digest.clone(),
        attempt: 1,
        kind: crate::runtime::run::RunKind::Task,
        work: None,
    }
}

pub(crate) fn tool_snapshot_digest(contracts: &[ToolContract]) -> String {
    let mut canonical_contracts = contracts
        .iter()
        .map(|contract| {
            let value =
                serde_json::to_value(contract).expect("tool contracts always serialize to JSON");
            canonicalize_json(value)
        })
        .collect::<Vec<_>>();
    canonical_contracts.sort_by(|left, right| {
        serde_json::to_vec(left)
            .expect("canonical JSON always serializes")
            .cmp(&serde_json::to_vec(right).expect("canonical JSON always serializes"))
    });
    let encoded =
        serde_json::to_vec(&canonical_contracts).expect("canonical tool contracts serialize");
    blake3::hash(&encoded).to_hex().to_string()
}

fn canonicalize_json(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonicalize_json).collect()),
        Value::Object(values) => {
            let mut entries = values.into_iter().collect::<Vec<_>>();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, canonicalize_json(value)))
                    .collect(),
            )
        }
        scalar => scalar,
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::*;
    use crate::runtime::graph::model::{
        GraphEdge, GraphLimits, GraphNode, NodeInputBinding, Predicate, ReplanCause, RetryPolicy,
        TemplateCandidate, TemplateCandidateStatus, ValueBinding, WorkflowTemplateVersion,
    };
    use crate::runtime::graph::planner::{
        GraphPlanner, GraphPlannerError, InitialPlanRequest, ReplanRequest, ReplanResult,
        StaticGraphPlanner,
    };

    struct QueueExecutor {
        results: StdMutex<VecDeque<Result<NodeExecutionOutput, NodeExecutionFailure>>>,
    }

    impl QueueExecutor {
        fn new(
            results: impl IntoIterator<Item = Result<NodeExecutionOutput, NodeExecutionFailure>>,
        ) -> Self {
            Self {
                results: StdMutex::new(results.into_iter().collect()),
            }
        }
    }

    #[async_trait]
    impl GraphNodeExecutor for QueueExecutor {
        async fn execute(
            &self,
            _request: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(output(json!({"ok": true}))))
        }
    }

    struct GateExecutor {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    struct GatePlanner {
        initial: GraphDefinition,
        replacement: GraphDefinition,
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    struct PlanGatePlanner {
        graph: GraphDefinition,
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl GraphPlanner for GatePlanner {
        async fn plan(
            &self,
            _request: InitialPlanRequest,
        ) -> Result<GraphDefinition, GraphPlannerError> {
            Ok(self.initial.clone())
        }

        async fn replan(&self, _request: ReplanRequest) -> Result<ReplanResult, GraphPlannerError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(ReplanResult {
                graph: self.replacement.clone(),
                explanation: "replacement".to_string(),
            })
        }
    }

    #[async_trait]
    impl GraphPlanner for PlanGatePlanner {
        async fn plan(
            &self,
            _request: InitialPlanRequest,
        ) -> Result<GraphDefinition, GraphPlannerError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(self.graph.clone())
        }

        async fn replan(&self, _request: ReplanRequest) -> Result<ReplanResult, GraphPlannerError> {
            Err(GraphPlannerError::NoStaticReplan)
        }
    }

    #[async_trait]
    impl GraphNodeExecutor for GateExecutor {
        async fn execute(
            &self,
            _request: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(output(json!({"ok": true})))
        }
    }

    fn setup(executor: Arc<dyn GraphNodeExecutor>) -> (tempfile::TempDir, GraphEngine) {
        let tmp = tempfile::tempdir().unwrap();
        let engine = engine_at(tmp.path().join("store"), executor);
        (tmp, engine)
    }

    fn engine_at(path: impl AsRef<Path>, executor: Arc<dyn GraphNodeExecutor>) -> GraphEngine {
        let runtime = Arc::new(crate::runtime::store::RuntimeStore::open(path).unwrap());
        let store = GraphStore::new(runtime);
        GraphEngine::new(store, executor)
    }

    async fn start_attempt(engine: &GraphEngine, run_id: &str) -> StartedAttempt {
        let lock = engine.run_lock(run_id).await;
        let _guard = lock.lock().await;
        engine.start_next_attempt(run_id).unwrap().unwrap()
    }

    fn output(value: Value) -> NodeExecutionOutput {
        NodeExecutionOutput {
            context_sources: Vec::new(),
            output: value,
            external_receipt_id: None,
        }
    }

    fn tool_contract(name: &str, description: &str) -> ToolContract {
        ToolContract {
            name: name.to_string(),
            feature: crate::features::FeatureId::new("test/tool").unwrap(),
            description: description.to_string(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            schema_hash: Some(format!("{name}-schema")),
            effect_class: EffectClass::ReadOnly,
            supports_idempotency: false,
        }
    }

    #[tokio::test]
    async fn candidate_test_run_persists_exact_prepared_provenance() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let definition = graph(vec![restricted_node("candidate")], Vec::new());
        let candidate = TemplateCandidate {
            origin_template: None,
            schema_version: GRAPH_SCHEMA_VERSION,
            candidate_id: "candidate-one".to_string(),
            revision: 1,
            status: TemplateCandidateStatus::Draft,
            origin_run_ids: vec!["origin-run".to_string()],
            proposed_graph: definition.clone(),
            intent: "repeat this task".to_string(),
            input_schema: json!({"type": "object"}),
            state_schema: json!({}),
            output_schema: json!({}),
            tool_schema_hashes: BTreeMap::new(),
            validation_reports: Vec::new(),
            created_at_ts: 1,
            updated_at_ts: 1,
        };
        engine
            .store()
            .put_candidate(CasWrite::create(candidate))
            .unwrap();
        let manager = super::super::templates::TemplateManager::new(engine.store().clone());
        let prepared = manager
            .prepare_candidate_test_run("candidate-one", &json!({"query": "changed"}))
            .unwrap();
        let expected = prepared.provenance.clone();
        let mut request = GraphRunRequest::new(
            "candidate-test-thread",
            prepared.graph,
            json!({"query": "changed"}),
        );
        request.candidate_test = Some(prepared.provenance);

        let run = engine.create_run(request).await.unwrap();

        assert_eq!(run.candidate_test, Some(expected.clone()));
        assert_eq!(
            engine
                .store()
                .get_run(&run.run_id)
                .unwrap()
                .unwrap()
                .value
                .candidate_test,
            Some(expected.clone())
        );
        assert_eq!(
            engine
                .store()
                .get_event(&run.run_id, 0)
                .unwrap()
                .unwrap()
                .value
                .payload["candidateTest"]["contentHash"],
            expected.content_hash
        );
    }

    fn tool_node(node_id: &str, effect_class: EffectClass) -> GraphNode {
        GraphNode {
            node_id: node_id.to_string(),
            kind: NodeKind::Tool {
                tool_name: "fake".to_string(),
                tool_schema_hash: None,
            },
            effect_class,
            input_bindings: vec![NodeInputBinding {
                target_pointer: String::new(),
                value: ValueBinding::Literal {
                    value: json!({"node": node_id}),
                },
            }],
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        }
    }

    fn graph(nodes: Vec<GraphNode>, edges: Vec<GraphEdge>) -> GraphDefinition {
        GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "test-graph".to_string(),
            entry_node_id: nodes.first().unwrap().node_id.clone(),
            terminal_node_ids: vec![nodes.last().unwrap().node_id.clone()],
            nodes,
            edges,
            limits: GraphLimits::default(),
        }
    }

    fn restricted_node(node_id: &str) -> GraphNode {
        GraphNode {
            node_id: node_id.to_string(),
            kind: NodeKind::RestrictedAgent {
                prompt: "Return an object".to_string(),
                allowed_tools: Vec::new(),
                output_schema: Some(json!({"type": "object"})),
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        }
    }

    fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
        GraphEdge {
            edge_id: id.to_string(),
            from_node_id: from.to_string(),
            to_node_id: to.to_string(),
            when: EdgeWhen::Always,
            priority: 0,
        }
    }

    #[tokio::test]
    async fn executes_linear_graph_with_atomic_event_sequence() {
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!({"value": 1}))),
            Ok(output(json!({"value": 2}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let definition = graph(
            vec![
                tool_node("first", EffectClass::Pure),
                tool_node("second", EffectClass::Pure),
            ],
            vec![edge("first-second", "first", "second")],
        );

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                definition,
                json!({"input": true}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(run.state.pointer("/nodes/first/value"), Some(&json!(1)));
        assert_eq!(run.state.pointer("/nodes/second/value"), Some(&json!(2)));
        let events = engine
            .store()
            .list_events(&run.run_id, None, usize::MAX)
            .unwrap();
        assert!(events
            .iter()
            .enumerate()
            .all(|(sequence, event)| event.value.sequence == sequence as u64));
        assert_eq!(
            events.last().unwrap().value.kind,
            RunEventKind::RunCompleted
        );
    }

    #[tokio::test]
    async fn caller_cancellation_does_not_strand_runtime_owned_driver() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let executor = Arc::new(GateExecutor {
            started: started.clone(),
            release: release.clone(),
        });
        let (_tmp, engine) = setup(executor);
        let mut request = GraphRunRequest::new(
            "thread",
            graph(vec![tool_node("leaf", EffectClass::Pure)], Vec::new()),
            json!({}),
        );
        request.run_id = Some("detached-driver".to_string());

        let caller = tokio::spawn({
            let engine = engine.clone();
            async move { engine.run(request).await }
        });
        started.notified().await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        release.notify_one();
        let completed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let run = engine
                    .store()
                    .get_run("detached-driver")
                    .unwrap()
                    .unwrap()
                    .value;
                if run.status == GraphRunStatus::Completed {
                    break run;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached graph driver should finish");
        assert_eq!(completed.status, GraphRunStatus::Completed);
    }

    #[tokio::test]
    async fn retries_only_retry_safe_failures() {
        let executor = Arc::new(QueueExecutor::new([
            Err(NodeExecutionFailure::transient("network", "offline")),
            Ok(output(json!({"ok": true}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut node = tool_node("work", EffectClass::ReadOnly);
        node.retry_policy.max_attempts = 2;

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![node], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Completed);
        let attempts = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].value.status, NodeExecutionStatus::Failed);
        assert_eq!(attempts[1].value.status, NodeExecutionStatus::Succeeded);
    }

    #[tokio::test]
    async fn exhausted_idempotent_write_is_operator_resolvable_effect_unknown() {
        let executor = Arc::new(QueueExecutor::new([
            Err(NodeExecutionFailure::transient("network", "offline")),
            Err(NodeExecutionFailure::transient("network", "still offline")),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut node = tool_node("write", EffectClass::IdempotentWrite);
        node.idempotency_key = Some(ValueBinding::Literal {
            value: json!("stable-operation"),
        });
        node.retry_policy.max_attempts = 2;

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![node], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::EffectUnknown);
        let effects = engine.store().list_effects(&run.run_id).unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].value.status, EffectReceiptStatus::Unknown);
    }

    #[tokio::test]
    async fn later_preflight_failure_cannot_erase_prior_write_uncertainty() {
        let executor = Arc::new(QueueExecutor::new([
            Err(NodeExecutionFailure::transient(
                "network",
                "first attempt may have committed",
            )),
            Err(NodeExecutionFailure::permanent(
                "incompatible_tool",
                "tool contract changed before the retry handler started",
            )),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut node = tool_node("write", EffectClass::IdempotentWrite);
        node.idempotency_key = Some(ValueBinding::Literal {
            value: json!("stable-operation"),
        });
        node.retry_policy.max_attempts = 2;

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![node], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::EffectUnknown);
        assert_eq!(
            run.suspension.as_ref().map(|value| value.reason),
            Some(GraphSuspensionReason::EffectUnknown)
        );
        let effects = engine.store().list_effects(&run.run_id).unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].value.status, EffectReceiptStatus::Unknown);
    }

    #[tokio::test]
    async fn cancelling_recovered_idempotent_write_keeps_prepared_effect_unresolved() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let mut node = tool_node("write", EffectClass::IdempotentWrite);
        node.idempotency_key = Some(ValueBinding::Literal {
            value: json!("stable-operation"),
        });
        let run = engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(vec![node], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();
        let first_attempt = start_attempt(&engine, &run.run_id).await;

        let recovery = engine.recover_incomplete().await.unwrap();
        assert_eq!(recovery.resumable_run_ids, vec![run.run_id.clone()]);
        let recovered = engine.store().get_run(&run.run_id).unwrap().unwrap().value;
        assert_eq!(recovered.status, GraphRunStatus::Running);
        assert!(recovered.running_node_id.is_none());

        let cancelled = engine.cancel(&run.run_id).await.unwrap();
        assert_eq!(cancelled.status, GraphRunStatus::EffectUnknown);
        assert_eq!(
            cancelled
                .suspension
                .as_ref()
                .and_then(|suspension| suspension.execution_id.as_deref()),
            Some(first_attempt.execution.execution_id.as_str())
        );
        assert!(cancelled.ready_node_ids.is_empty());
        let effect = engine.store().list_effects(&run.run_id).unwrap().remove(0);
        assert_eq!(effect.value.status, EffectReceiptStatus::Unknown);
        let execution = engine
            .store()
            .get_node_execution(&run.run_id, &first_attempt.execution.execution_id)
            .unwrap()
            .unwrap();
        assert_eq!(execution.value.status, NodeExecutionStatus::EffectUnknown);
    }

    #[tokio::test]
    async fn cancelling_in_flight_idempotent_write_preserves_resolution_path() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let executor = Arc::new(GateExecutor {
            started: started.clone(),
            release: release.clone(),
        });
        let (_tmp, engine) = setup(executor);
        let mut node = tool_node("write", EffectClass::IdempotentWrite);
        node.idempotency_key = Some(ValueBinding::Literal {
            value: json!("stable-operation"),
        });
        let mut request = GraphRunRequest::new("thread", graph(vec![node], Vec::new()), json!({}));
        request.run_id = Some("cancelled-write".to_string());
        let caller = tokio::spawn({
            let engine = engine.clone();
            async move { engine.run(request).await }
        });
        started.notified().await;

        let cancelled = engine.cancel("cancelled-write").await.unwrap();
        assert_eq!(cancelled.status, GraphRunStatus::EffectUnknown);
        assert_eq!(
            cancelled.suspension.unwrap().reason,
            GraphSuspensionReason::EffectUnknown
        );
        release.notify_one();
        let _ = caller.await.unwrap().unwrap();
        let persisted = engine
            .store()
            .get_run("cancelled-write")
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(persisted.status, GraphRunStatus::EffectUnknown);
    }

    #[tokio::test]
    async fn non_idempotent_ambiguity_suspends_without_replay() {
        let executor = Arc::new(QueueExecutor::new([Err(
            NodeExecutionFailure::effect_unknown("timeout", "may have happened"),
        )]));
        let (_tmp, engine) = setup(executor);
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![tool_node("write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::EffectUnknown);
        assert_eq!(
            run.suspension.as_ref().map(|value| value.reason),
            Some(GraphSuspensionReason::EffectUnknown)
        );
        let attempts = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(attempts.len(), 1);
        let effects = engine.store().list_effects(&run.run_id).unwrap();
        assert_eq!(effects[0].value.status, EffectReceiptStatus::Unknown);
    }

    #[tokio::test]
    async fn post_dispatch_write_validation_failure_is_effect_unknown() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!({"ok": true})))]));
        let (_tmp, engine) = setup(executor);
        let mut node = tool_node("write", EffectClass::NonIdempotentWrite);
        node.postcondition = Some(Predicate::Truthy {
            value: ValueBinding::Literal {
                value: Value::Bool(false),
            },
        });

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![node], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::EffectUnknown);
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(
            executions[0].value.status,
            NodeExecutionStatus::EffectUnknown
        );
        assert!(executions[0].value.output.is_none());
        assert!(run.state.pointer("/nodes/write").is_none());
        assert_eq!(run.state_revision, 0);
        let effects = engine.store().list_effects(&run.run_id).unwrap();
        assert_eq!(effects[0].value.status, EffectReceiptStatus::Unknown);
    }

    #[tokio::test]
    async fn engine_centrally_rejects_oversized_executor_output() {
        let oversized = "x".repeat(MAX_NODE_OUTPUT_BYTES);
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!(oversized)))]));
        let (_tmp, engine) = setup(executor);

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![tool_node("large", EffectClass::Pure)], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Failed);
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(
            executions[0].value.error_code.as_deref(),
            Some("output_too_large")
        );
        assert!(executions[0].value.output.is_none());
        assert!(run.state.pointer("/nodes/large").is_none());
    }

    #[tokio::test]
    async fn engine_centrally_rejects_oversized_expand_output() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let expand = GraphNode {
            node_id: "expand".to_string(),
            kind: NodeKind::Expand {
                items: ValueBinding::Input {
                    pointer: "/items".to_string(),
                },
                item_name: "item".to_string(),
                max_items: 1,
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        };
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![expand], Vec::new()),
                json!({"items": ["x".repeat(MAX_NODE_OUTPUT_BYTES)]}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Failed);
        assert!(run
            .error
            .as_deref()
            .is_some_and(|error| error.contains("maximum")));
    }

    #[tokio::test]
    async fn engine_centrally_rejects_oversized_approval_output() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let approval = GraphNode {
            node_id: "approve".to_string(),
            kind: NodeKind::Approval {
                prompt: "Continue?".to_string(),
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        };
        let suspended = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![approval], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        let failed = engine
            .resolve_approval(
                &suspended.run_id,
                true,
                json!({"note": "x".repeat(MAX_NODE_OUTPUT_BYTES)}),
            )
            .await
            .unwrap();
        assert_eq!(failed.status, GraphRunStatus::Failed);
        assert!(failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("maximum")));
    }

    #[tokio::test]
    async fn failed_output_pointer_commit_does_not_publish_staged_output() {
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!("scalar"))),
            Ok(output(json!({"value": 2}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut first = tool_node("first", EffectClass::ReadOnly);
        first.output_pointer = Some("/custom/child".to_string());
        let mut second = tool_node("second", EffectClass::ReadOnly);
        second.output_pointer = Some("/custom/child/value".to_string());
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![first, second],
                    vec![edge("first-second", "first", "second")],
                ),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Failed);
        assert_eq!(run.state.pointer("/nodes/first"), Some(&json!("scalar")));
        assert!(run.state.pointer("/nodes/second").is_none());
        assert_eq!(run.state.pointer("/custom/child"), Some(&json!("scalar")));
        assert_eq!(run.state_revision, 2);
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(executions.len(), 2);
        assert_eq!(executions[1].value.status, NodeExecutionStatus::Failed);
        assert!(executions[1].value.output.is_none());
    }

    #[tokio::test]
    async fn oversized_materialized_input_fails_before_dispatch_without_persisting_it() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(
            json!({"unexpected": true}),
        ))]));
        let (_tmp, engine) = setup(executor);
        let mut node = tool_node("bounded", EffectClass::ReadOnly);
        node.input_bindings = vec![NodeInputBinding {
            target_pointer: "/payload".to_string(),
            value: ValueBinding::Literal {
                value: Value::String("x".repeat(MAX_NODE_INPUT_BYTES + 1)),
            },
        }];
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![node], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Failed);
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(
            executions[0].value.error_code.as_deref(),
            Some("input_too_large")
        );
        assert_eq!(executions[0].value.input, Value::Null);
        assert!(run.state.pointer("/nodes/bounded").is_none());
    }

    #[tokio::test]
    async fn ordinary_failed_run_can_activate_one_validated_replan() {
        let executor = Arc::new(QueueExecutor::new([
            Err(NodeExecutionFailure::permanent(
                "bad_input",
                "first plan failed",
            )),
            Ok(output(json!({"ok": true}))),
        ]));
        let tmp = tempfile::tempdir().unwrap();
        let initial = graph(vec![restricted_node("first")], Vec::new());
        let replacement = graph(vec![restricted_node("second")], Vec::new());
        let planner = StaticGraphPlanner::new(initial.clone()).with_replan(ReplanResult {
            graph: replacement,
            explanation: "use the corrected reasoning node".to_string(),
        });
        let engine = engine_at(tmp.path().join("store"), executor).with_planner(Arc::new(planner));

        let run = engine
            .run(GraphRunRequest::new("thread", initial, json!({})))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(run.replan_count, 1);
        assert_eq!(run.active_plan_revision, 2);
        assert_eq!(engine.store().list_plans(&run.run_id).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cancelling_in_flight_replan_cannot_activate_replacement() {
        let executor = Arc::new(QueueExecutor::new([Err(NodeExecutionFailure::permanent(
            "bad_input",
            "first plan failed",
        ))]));
        let tmp = tempfile::tempdir().unwrap();
        let initial = graph(vec![restricted_node("first")], Vec::new());
        let replacement = graph(vec![restricted_node("second")], Vec::new());
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let planner = GatePlanner {
            initial: initial.clone(),
            replacement,
            started: started.clone(),
            release: release.clone(),
        };
        let engine = engine_at(tmp.path().join("store"), executor).with_planner(Arc::new(planner));
        let mut request = GraphRunRequest::new("thread", initial, json!({}));
        request.run_id = Some("cancel-replan".to_string());
        let caller = tokio::spawn({
            let engine = engine.clone();
            async move { engine.run(request).await }
        });

        started.notified().await;
        assert_eq!(
            engine
                .store()
                .get_run("cancel-replan")
                .unwrap()
                .unwrap()
                .value
                .status,
            GraphRunStatus::Replanning
        );
        let cancelled = engine.cancel("cancel-replan").await.unwrap();
        assert_eq!(cancelled.status, GraphRunStatus::Cancelled);
        release.notify_one();
        let _ = caller.await.unwrap().unwrap();

        let persisted = engine
            .store()
            .get_run("cancel-replan")
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(persisted.status, GraphRunStatus::Cancelled);
        assert_eq!(persisted.active_plan_revision, 1);
        assert_eq!(engine.store().list_plans("cancel-replan").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn approval_node_requires_explicit_resolution() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let approval = GraphNode {
            node_id: "approve".to_string(),
            kind: NodeKind::Approval {
                prompt: "Continue?".to_string(),
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        };
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![approval], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Suspended);

        let completed = engine
            .resolve_approval(&run.run_id, true, json!({"by": "owner"}))
            .await
            .unwrap();
        assert_eq!(completed.status, GraphRunStatus::Completed);
        assert_eq!(
            completed.state.pointer("/nodes/approve/approved"),
            Some(&Value::Bool(true))
        );
    }

    #[tokio::test]
    async fn inactive_branch_is_propagated_to_join() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!({
            "path": "yes"
        })))]));
        let (_tmp, engine) = setup(executor);
        let guard = GraphNode {
            node_id: "guard".to_string(),
            kind: NodeKind::Guard {
                predicate: Predicate::Truthy {
                    value: ValueBinding::Input {
                        pointer: "/takeYes".to_string(),
                    },
                },
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        };
        let yes = tool_node("yes", EffectClass::Pure);
        let no = tool_node("no", EffectClass::Pure);
        let join = GraphNode {
            node_id: "join".to_string(),
            kind: NodeKind::Join {
                mode: JoinMode::All,
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        };
        let branch_value = ValueBinding::NodeOutput {
            node_id: "guard".to_string(),
            pointer: "/matched".to_string(),
        };
        let definition = graph(
            vec![guard, yes, no, join],
            vec![
                GraphEdge {
                    edge_id: "guard-yes".to_string(),
                    from_node_id: "guard".to_string(),
                    to_node_id: "yes".to_string(),
                    when: EdgeWhen::Predicate {
                        predicate: Predicate::Truthy {
                            value: branch_value.clone(),
                        },
                    },
                    priority: 0,
                },
                GraphEdge {
                    edge_id: "guard-no".to_string(),
                    from_node_id: "guard".to_string(),
                    to_node_id: "no".to_string(),
                    when: EdgeWhen::Predicate {
                        predicate: Predicate::Not {
                            predicate: Box::new(Predicate::Truthy {
                                value: branch_value,
                            }),
                        },
                    },
                    priority: 0,
                },
                edge("yes-join", "yes", "join"),
                edge("no-join", "no", "join"),
            ],
        );

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                definition,
                json!({"takeYes": true}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Completed);
        assert!(run.state.pointer("/nodes/yes").is_some());
        assert!(run.state.pointer("/nodes/no").is_none());
        assert_eq!(
            run.state.pointer("/_graph/skippedNodes/0"),
            Some(&json!("no"))
        );
        assert!(run.state.pointer("/nodes/join").is_some());
    }

    #[tokio::test]
    async fn restart_requeues_safe_node_but_quarantines_unknown_write() {
        let safe_executor = Arc::new(QueueExecutor::new([Ok(output(json!({"ok": true})))]));
        let (_tmp, safe_engine) = setup(safe_executor);
        let safe = safe_engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();
        let run_lock = safe_engine.run_lock(&safe.run_id).await;
        let _guard = run_lock.lock().await;
        safe_engine.start_next_attempt(&safe.run_id).unwrap();
        drop(_guard);

        let report = safe_engine.recover_incomplete().await.unwrap();
        assert_eq!(report.resumed, 1);
        let completed = safe_engine.run_to_completion(&safe.run_id).await.unwrap();
        assert_eq!(completed.status, GraphRunStatus::Completed);

        let write_executor = Arc::new(QueueExecutor::new([]));
        let (_tmp2, write_engine) = setup(write_executor);
        let write = write_engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![tool_node("write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                json!({}),
            ))
            .await
            .unwrap();
        let write_lock = write_engine.run_lock(&write.run_id).await;
        let _write_guard = write_lock.lock().await;
        write_engine.start_next_attempt(&write.run_id).unwrap();
        drop(_write_guard);

        let report = write_engine.recover_incomplete().await.unwrap();
        assert_eq!(report.effect_unknown, 1);
        let recovered = write_engine
            .store()
            .get_run(&write.run_id)
            .unwrap()
            .unwrap();
        assert_eq!(recovered.value.status, GraphRunStatus::EffectUnknown);
    }

    #[tokio::test]
    async fn recovery_cancels_resumable_children_of_effect_unknown_parent() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let parent = engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![tool_node("write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                json!({}),
            ))
            .await
            .unwrap();
        let parent_lock = engine.run_lock(&parent.run_id).await;
        let parent_guard = parent_lock.lock().await;
        let parent_attempt = engine.start_next_attempt(&parent.run_id).unwrap().unwrap();
        drop(parent_guard);

        let safe_graph = graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new());
        let child = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(parent.run_id.clone()),
                parent_execution_id: Some(parent_attempt.execution.execution_id),
                template: None,
                candidate_test: None,
                graph: safe_graph.clone(),
                inputs: json!({}),
            })
            .await
            .unwrap();
        let child_lock = engine.run_lock(&child.run_id).await;
        let child_guard = child_lock.lock().await;
        let child_attempt = engine.start_next_attempt(&child.run_id).unwrap().unwrap();
        drop(child_guard);
        let grandchild = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(child.run_id.clone()),
                parent_execution_id: Some(child_attempt.execution.execution_id),
                template: None,
                candidate_test: None,
                graph: safe_graph,
                inputs: json!({}),
            })
            .await
            .unwrap();

        let report = engine.recover_incomplete().await.unwrap();

        assert_eq!(report.effect_unknown, 1);
        assert_eq!(report.resumed, 0);
        assert!(report.resumable_run_ids.is_empty());
        assert_eq!(
            engine
                .store()
                .get_run(&parent.run_id)
                .unwrap()
                .unwrap()
                .value
                .status,
            GraphRunStatus::EffectUnknown
        );
        for run_id in [&child.run_id, &grandchild.run_id] {
            assert_eq!(
                engine
                    .store()
                    .get_run(run_id)
                    .unwrap()
                    .unwrap()
                    .value
                    .status,
                GraphRunStatus::Cancelled
            );
        }
    }

    #[tokio::test]
    async fn child_creation_rejects_completed_parent() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([Ok(output(
            json!({"done": true}),
        ))])));
        let parent = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(parent.status, GraphRunStatus::Completed);
        let error = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(parent.run_id),
                parent_execution_id: Some("finished-parent-attempt".to_string()),
                template: None,
                candidate_test: None,
                graph: graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new()),
                inputs: json!({}),
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("parent node execution"));
    }

    #[tokio::test]
    async fn expand_maps_each_item_serially_and_aggregates_outputs() {
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!({"value": 10}))),
            Ok(output(json!({"value": 20}))),
            Ok(output(json!({"value": 30}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let definition = expansion_graph();

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                definition,
                json!({"items": [1, 2, 3]}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(
            run.state.pointer("/nodes/worker"),
            Some(&json!([
                {"value": 10},
                {"value": 20},
                {"value": 30}
            ]))
        );
        let mapped = engine
            .store()
            .list_node_executions(&run.run_id)
            .unwrap()
            .into_iter()
            .filter(|execution| execution.value.node_id == "worker")
            .collect::<Vec<_>>();
        assert_eq!(mapped.len(), 3);
        assert_eq!(
            mapped
                .iter()
                .map(|execution| execution.value.expansion.as_ref().unwrap().index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(mapped.iter().all(|execution| execution.value.attempt == 1));
    }

    #[tokio::test]
    async fn empty_expansion_is_a_vacuous_success_and_continues_downstream() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!({"done": true})))]));
        let (_tmp, engine) = setup(executor);
        let mut definition = expansion_graph();
        definition
            .nodes
            .push(tool_node("finish", EffectClass::Pure));
        definition
            .edges
            .push(edge("worker-finish", "worker", "finish"));
        definition.terminal_node_ids = vec!["finish".to_string()];

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                definition,
                json!({"items": []}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(run.state.pointer("/nodes/worker"), Some(&json!([])));
        assert_eq!(run.state.pointer("/nodes/finish/done"), Some(&json!(true)));
        assert!(!engine
            .store()
            .list_node_executions(&run.run_id)
            .unwrap()
            .iter()
            .any(|execution| execution.value.node_id == "worker"));
    }

    #[tokio::test]
    async fn expand_retries_only_the_failed_item() {
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!({"value": 10}))),
            Err(NodeExecutionFailure::transient("temporary", "retry item")),
            Ok(output(json!({"value": 20}))),
            Ok(output(json!({"value": 30}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut definition = expansion_graph();
        definition
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "worker")
            .unwrap()
            .retry_policy
            .max_attempts = 2;

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                definition,
                json!({"items": [1, 2, 3]}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Completed);
        let mapped = engine
            .store()
            .list_node_executions(&run.run_id)
            .unwrap()
            .into_iter()
            .filter(|execution| execution.value.node_id == "worker")
            .map(|execution| {
                (
                    execution.value.expansion.unwrap().index,
                    execution.value.attempt,
                    execution.value.status,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            mapped,
            vec![
                (0, 1, NodeExecutionStatus::Succeeded),
                (1, 1, NodeExecutionStatus::Failed),
                (1, 2, NodeExecutionStatus::Succeeded),
                (2, 1, NodeExecutionStatus::Succeeded),
            ]
        );
    }

    #[tokio::test]
    async fn restart_requeues_the_exact_expansion_item_from_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store");
        let run_id = {
            let engine = engine_at(&path, Arc::new(QueueExecutor::new([])));
            let run = engine
                .create_run(GraphRunRequest::new(
                    "thread",
                    expansion_graph(),
                    json!({"items": ["a", "b"]}),
                ))
                .await
                .unwrap();
            engine.step(&run.run_id).await.unwrap();
            let lock = engine.run_lock(&run.run_id).await;
            let guard = lock.lock().await;
            let started = engine.start_next_attempt(&run.run_id).unwrap().unwrap();
            assert_eq!(started.execution.expansion.as_ref().unwrap().index, 0);
            drop(guard);
            run.run_id
        };

        let engine = engine_at(
            &path,
            Arc::new(QueueExecutor::new([
                Ok(output(json!({"value": "a"}))),
                Ok(output(json!({"value": "b"}))),
            ])),
        );
        let recovery = engine.recover_incomplete().await.unwrap();
        assert_eq!(recovery.resumed, 1);
        let run = engine.run_to_completion(&run_id).await.unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(
            run.state.pointer("/nodes/worker"),
            Some(&json!([{"value": "a"}, {"value": "b"}]))
        );
        let attempts = engine.store().list_node_executions(&run_id).unwrap();
        assert!(attempts.iter().any(|execution| {
            execution.value.node_id == "worker"
                && execution.value.attempt == 1
                && execution.value.status == NodeExecutionStatus::Interrupted
                && execution.value.expansion.as_ref().unwrap().index == 0
        }));
        assert!(attempts.iter().any(|execution| {
            execution.value.node_id == "worker"
                && execution.value.attempt == 2
                && execution.value.status == NodeExecutionStatus::Succeeded
                && execution.value.expansion.as_ref().unwrap().index == 0
        }));
    }

    #[tokio::test]
    async fn operator_resolves_unknown_effect_without_automatic_replay() {
        let executor = Arc::new(QueueExecutor::new([Err(
            NodeExecutionFailure::effect_unknown("transport", "outcome unknown"),
        )]));
        let (_tmp, engine) = setup(executor);
        engine
            .set_tool_contracts(vec![ToolContract {
                name: "fake".to_string(),
                feature: crate::features::FeatureId::new("test/fake").unwrap(),
                description: "test tool".to_string(),
                input_schema: json!({}),
                output_schema: json!({
                    "type": "object",
                    "properties": {"receipt": {"type": "string"}},
                    "required": ["receipt"]
                }),
                schema_hash: None,
                effect_class: EffectClass::NonIdempotentWrite,
                supports_idempotency: false,
            }])
            .await;
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![tool_node("write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::EffectUnknown);

        let invalid = engine
            .resolve_effect(
                &run.run_id,
                EffectResolution::Committed {
                    output: json!({"receipt": 1}),
                    external_receipt_id: Some("invalid".to_string()),
                },
            )
            .await
            .unwrap_err();
        assert!(invalid
            .to_string()
            .contains("does not satisfy its JSON Schema"));
        assert_eq!(
            engine
                .store()
                .get_run(&run.run_id)
                .unwrap()
                .unwrap()
                .value
                .status,
            GraphRunStatus::EffectUnknown
        );

        let resolved = engine
            .resolve_effect(
                &run.run_id,
                EffectResolution::Committed {
                    output: json!({"receipt": "external-1"}),
                    external_receipt_id: Some("external-1".to_string()),
                },
            )
            .await
            .unwrap();
        assert_eq!(resolved.status, GraphRunStatus::Completed);
        assert_eq!(
            resolved.state.pointer("/nodes/write/receipt"),
            Some(&json!("external-1"))
        );
        assert_eq!(
            engine
                .store()
                .list_node_executions(&run.run_id)
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn effect_resolution_uses_atomic_attempt_causality_not_historical_siblings() {
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!({"oldWrite": true}))),
            Ok(output(json!({"currentRead": true}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut parent_node = tool_node("parent-write", EffectClass::IdempotentWrite);
        parent_node.retry_policy.max_attempts = 2;
        parent_node.idempotency_key = Some(ValueBinding::Literal {
            value: json!("parent-write-key"),
        });
        let parent = engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(vec![parent_node], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        let first_attempt = start_attempt(&engine, &parent.run_id).await;
        let old_child = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(parent.run_id.clone()),
                parent_execution_id: Some(first_attempt.execution.execution_id.clone()),
                template: None,
                candidate_test: None,
                graph: graph(
                    vec![tool_node(
                        "old-child-write",
                        EffectClass::NonIdempotentWrite,
                    )],
                    Vec::new(),
                ),
                inputs: json!({}),
            })
            .await
            .unwrap();
        let old_child = engine.run_to_completion(&old_child.run_id).await.unwrap();
        assert_eq!(old_child.status, GraphRunStatus::Completed);
        let parent_stored = engine.store().get_run(&parent.run_id).unwrap().unwrap();
        let retriable = engine
            .finish_failure(
                parent_stored,
                &first_attempt,
                NodeExecutionFailure::transient("retry", "retry parent"),
            )
            .unwrap();
        assert_eq!(retriable.status, GraphRunStatus::Running);

        let second_attempt = start_attempt(&engine, &parent.run_id).await;
        let current_child = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(parent.run_id.clone()),
                parent_execution_id: Some(second_attempt.execution.execution_id.clone()),
                template: None,
                candidate_test: None,
                graph: graph(
                    vec![tool_node("current-child-read", EffectClass::ReadOnly)],
                    Vec::new(),
                ),
                inputs: json!({}),
            })
            .await
            .unwrap();
        let current_child = engine
            .run_to_completion(&current_child.run_id)
            .await
            .unwrap();
        assert_eq!(current_child.status, GraphRunStatus::Completed);
        let parent_stored = engine.store().get_run(&parent.run_id).unwrap().unwrap();
        let unknown = engine
            .finish_failure(
                parent_stored,
                &second_attempt,
                NodeExecutionFailure::effect_unknown("unknown", "current attempt is ambiguous"),
            )
            .unwrap();
        assert_eq!(unknown.status, GraphRunStatus::EffectUnknown);

        let resolved = engine
            .resolve_effect(
                &parent.run_id,
                EffectResolution::NotCommitted { retry: false },
            )
            .await
            .unwrap();
        assert_eq!(resolved.status, GraphRunStatus::Failed);
    }

    #[tokio::test]
    async fn not_committed_resolution_rejects_write_in_exact_causal_child() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!({"wrote": true})))]));
        let (_tmp, engine) = setup(executor);
        let parent = engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![tool_node("parent-write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                json!({}),
            ))
            .await
            .unwrap();
        let attempt = start_attempt(&engine, &parent.run_id).await;
        let child = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(parent.run_id.clone()),
                parent_execution_id: Some(attempt.execution.execution_id.clone()),
                template: None,
                candidate_test: None,
                graph: graph(
                    vec![tool_node("child-write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                inputs: json!({}),
            })
            .await
            .unwrap();
        let child = engine.run_to_completion(&child.run_id).await.unwrap();
        assert_eq!(child.status, GraphRunStatus::Completed);
        let parent_stored = engine.store().get_run(&parent.run_id).unwrap().unwrap();
        engine
            .finish_failure(
                parent_stored,
                &attempt,
                NodeExecutionFailure::effect_unknown("unknown", "parent result unknown"),
            )
            .unwrap();

        let error = engine
            .resolve_effect(
                &parent.run_id,
                EffectResolution::NotCommitted { retry: false },
            )
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("contains a committed or unresolved write"));
    }

    #[tokio::test]
    async fn causal_child_can_continue_below_effect_unknown_ancestor() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let parent = engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![tool_node("parent-write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                json!({}),
            ))
            .await
            .unwrap();
        let parent_attempt = start_attempt(&engine, &parent.run_id).await;
        let child = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(parent.run_id.clone()),
                parent_execution_id: Some(parent_attempt.execution.execution_id.clone()),
                template: None,
                candidate_test: None,
                graph: graph(
                    vec![tool_node("child-read", EffectClass::ReadOnly)],
                    Vec::new(),
                ),
                inputs: json!({}),
            })
            .await
            .unwrap();
        let parent_stored = engine.store().get_run(&parent.run_id).unwrap().unwrap();
        engine
            .finish_failure(
                parent_stored,
                &parent_attempt,
                NodeExecutionFailure::effect_unknown("unknown", "parent result unknown"),
            )
            .unwrap();

        let child_attempt = start_attempt(&engine, &child.run_id).await;
        let grandchild = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(child.run_id),
                parent_execution_id: Some(child_attempt.execution.execution_id),
                template: None,
                candidate_test: None,
                graph: graph(
                    vec![tool_node("grandchild-read", EffectClass::ReadOnly)],
                    Vec::new(),
                ),
                inputs: json!({}),
            })
            .await
            .unwrap();
        assert_eq!(
            grandchild.parent_run_id.as_deref(),
            Some(child_attempt.run.run_id.as_str())
        );
    }

    #[tokio::test]
    async fn changed_retry_request_preserves_original_receipt_and_fails_closed() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!({"value": 1})))]));
        let (_tmp, engine) = setup(executor);
        let mut producer = tool_node("producer", EffectClass::ReadOnly);
        producer.output_pointer = Some("/custom".to_string());
        let mut writer = tool_node("writer", EffectClass::IdempotentWrite);
        writer.retry_policy.max_attempts = 2;
        writer.idempotency_key = Some(ValueBinding::Literal {
            value: json!("writer-key"),
        });
        writer.input_bindings = vec![NodeInputBinding {
            target_pointer: String::new(),
            value: ValueBinding::State {
                pointer: "/custom".to_string(),
            },
        }];
        let run = engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![producer, writer],
                    vec![edge("producer-writer", "producer", "writer")],
                ),
                json!({}),
            ))
            .await
            .unwrap();
        let after_producer = engine.step(&run.run_id).await.unwrap();
        assert_eq!(
            after_producer.state.pointer("/custom/value"),
            Some(&json!(1))
        );

        let first_attempt = start_attempt(&engine, &run.run_id).await;
        let first_request_hash = first_attempt.execution.input_hash.clone();
        let stored = engine.store().get_run(&run.run_id).unwrap().unwrap();
        engine
            .finish_failure(
                stored,
                &first_attempt,
                NodeExecutionFailure::transient("retry", "retry with durable identity"),
            )
            .unwrap();

        let stored = engine.store().get_run(&run.run_id).unwrap().unwrap();
        let mut changed = stored.value;
        changed.state["custom"]["value"] = json!(2);
        changed.state_revision = changed.state_revision.saturating_add(1);
        changed.updated_at_ts = now_u64();
        let events = append_events(
            &mut changed,
            vec![EventSpec::run(
                RunEventKind::RunResumed,
                json!({"testMutation": true}),
            )],
        )
        .unwrap();
        engine
            .store()
            .commit_run_events(CasWrite::update(changed, stored.revision), events)
            .unwrap();

        let second_attempt = start_attempt(&engine, &run.run_id).await;
        assert_eq!(
            second_attempt
                .preflight_failure
                .as_ref()
                .map(|failure| failure.code.as_str()),
            Some("idempotency_identity_changed")
        );
        let failure = second_attempt.preflight_failure.clone().unwrap();
        let stored = engine.store().get_run(&run.run_id).unwrap().unwrap();
        let failed = engine
            .finish_failure(stored, &second_attempt, failure)
            .unwrap();
        assert_eq!(failed.status, GraphRunStatus::EffectUnknown);
        let receipt = engine
            .store()
            .list_effects(&run.run_id)
            .unwrap()
            .pop()
            .unwrap()
            .value;
        assert_eq!(receipt.request_hash, first_request_hash);
        assert_eq!(receipt.status, EffectReceiptStatus::Unknown);
    }

    #[tokio::test]
    async fn invalid_runtime_idempotency_value_is_a_durable_preflight_failure() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(
            json!({"unexpected": true}),
        ))]));
        let (_tmp, engine) = setup(executor);
        let mut writer = tool_node("writer", EffectClass::IdempotentWrite);
        writer.idempotency_key = Some(ValueBinding::Input {
            pointer: "/operationKey".to_string(),
        });
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![writer], Vec::new()),
                json!({"operationKey": {"not": "a scalar"}}),
            ))
            .await
            .unwrap();

        assert_eq!(run.status, GraphRunStatus::Failed);
        let execution = engine
            .store()
            .list_node_executions(&run.run_id)
            .unwrap()
            .pop()
            .unwrap()
            .value;
        assert_eq!(
            execution.error_code.as_deref(),
            Some("invalid_idempotency_key")
        );
        assert!(execution.output.is_none());
        let receipt = engine
            .store()
            .list_effects(&run.run_id)
            .unwrap()
            .pop()
            .unwrap()
            .value;
        assert_eq!(receipt.status, EffectReceiptStatus::NotCommitted);
    }

    #[tokio::test]
    async fn confirmed_not_committed_effect_can_be_explicitly_retried() {
        let executor = Arc::new(QueueExecutor::new([
            Err(NodeExecutionFailure::effect_unknown(
                "transport",
                "outcome unknown",
            )),
            Ok(output(json!({"receipt": "retry"}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(
                    vec![tool_node("write", EffectClass::NonIdempotentWrite)],
                    Vec::new(),
                ),
                json!({}),
            ))
            .await
            .unwrap();

        let retry = engine
            .resolve_effect(&run.run_id, EffectResolution::NotCommitted { retry: true })
            .await
            .unwrap();
        assert_eq!(retry.status, GraphRunStatus::Running);
        let completed = engine.run_to_completion(&run.run_id).await.unwrap();
        assert_eq!(completed.status, GraphRunStatus::Completed);
        let attempts = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].value.status, NodeExecutionStatus::Interrupted);
        assert_eq!(attempts[1].value.attempt, 2);
    }

    #[tokio::test]
    async fn changed_tool_snapshot_suspends_until_identical_snapshot_is_republished() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!({"ok": true})))]));
        let (_tmp, engine) = setup(executor);
        let original = vec![tool_contract("read", "original")];
        engine.set_tool_snapshot(7, original.clone()).await;
        let run = engine
            .create_run(GraphRunRequest::new(
                "thread",
                graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();

        engine
            .set_tool_snapshot(8, vec![tool_contract("read", "replacement")])
            .await;
        let suspended = engine.run_to_completion(&run.run_id).await.unwrap();

        assert_eq!(suspended.status, GraphRunStatus::Suspended);
        let suspension = suspended.suspension.unwrap();
        assert_eq!(suspension.reason, GraphSuspensionReason::IncompatibleTool);
        assert_eq!(
            suspension.payload["code"],
            json!("incompatible_tool_snapshot")
        );

        let error = engine.resume(&run.run_id).await.unwrap_err();
        assert!(error.to_string().contains("tool snapshot mismatch remains"));

        engine.set_tool_snapshot(1, original).await;
        let resumed = engine.resume(&run.run_id).await.unwrap();
        assert_eq!(resumed.status, GraphRunStatus::Running);
        let completed = engine.run_to_completion(&run.run_id).await.unwrap();
        assert_eq!(completed.status, GraphRunStatus::Completed);
    }

    #[tokio::test]
    async fn planner_and_run_creation_use_one_tool_snapshot() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let planner = Arc::new(PlanGatePlanner {
            graph: graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new()),
            started: started.clone(),
            release: release.clone(),
        });
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let engine = engine.with_planner(planner);
        let planning_contracts = vec![tool_contract("read", "planning")];
        let planning_digest = tool_snapshot_digest(&planning_contracts);
        engine.set_tool_snapshot(41, planning_contracts).await;

        let task_engine = engine.clone();
        let task =
            tokio::spawn(
                async move { task_engine.plan_and_run("thread", "read", json!({})).await },
            );
        started.notified().await;
        let replacement = vec![tool_contract("read", "replacement")];
        let replacement_digest = tool_snapshot_digest(&replacement);
        engine.set_tool_snapshot(42, replacement).await;
        release.notify_one();

        let run = task.await.unwrap().unwrap();
        assert_eq!(run.tool_snapshot_digest, planning_digest);
        assert_ne!(run.tool_snapshot_digest, replacement_digest);
        assert_eq!(run.status, GraphRunStatus::Suspended);
        assert_eq!(
            run.suspension.unwrap().payload["code"],
            json!("incompatible_tool_snapshot")
        );
        assert!(engine
            .store()
            .list_node_executions(&run.run_id)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn tool_snapshot_identity_survives_generation_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store");
        let contracts = vec![tool_contract("read", "stable")];
        let run_id = {
            let engine = engine_at(&path, Arc::new(QueueExecutor::new([])));
            engine.set_tool_snapshot(99, contracts.clone()).await;
            engine
                .create_run(GraphRunRequest::new(
                    "thread",
                    graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new()),
                    json!({}),
                ))
                .await
                .unwrap()
                .run_id
        };

        let engine = engine_at(
            &path,
            Arc::new(QueueExecutor::new([Ok(output(json!({"ok": true})))])),
        );
        engine.set_tool_snapshot(1, contracts).await;
        let recovery = engine.recover_incomplete().await.unwrap();
        assert_eq!(recovery.resumable_run_ids, vec![run_id.clone()]);
        let completed = engine.run_to_completion(&run_id).await.unwrap();
        assert_eq!(completed.status, GraphRunStatus::Completed);
    }

    #[test]
    fn tool_snapshot_digest_is_canonical_and_order_independent() {
        let first = ToolContract {
            input_schema: json!({
                "type": "object",
                "properties": {"b": {"type": "number"}, "a": {"type": "string"}}
            }),
            ..tool_contract("first", "first")
        };
        let equivalent_first = ToolContract {
            input_schema: json!({
                "properties": {"a": {"type": "string"}, "b": {"type": "number"}},
                "type": "object"
            }),
            ..tool_contract("first", "first")
        };
        let second = tool_contract("second", "second");

        assert_eq!(
            tool_snapshot_digest(&[first, second.clone()]),
            tool_snapshot_digest(&[second, equivalent_first])
        );
    }

    #[tokio::test]
    async fn cancelling_parent_cancels_planned_descendants() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let definition = graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new());
        let parent = engine
            .create_run(GraphRunRequest::new(
                "thread",
                definition.clone(),
                json!({}),
            ))
            .await
            .unwrap();
        let parent_lock = engine.run_lock(&parent.run_id).await;
        let parent_guard = parent_lock.lock().await;
        let parent_attempt = engine.start_next_attempt(&parent.run_id).unwrap().unwrap();
        drop(parent_guard);
        let child = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: Some(parent.run_id.clone()),
                parent_execution_id: Some(parent_attempt.execution.execution_id),
                template: None,
                candidate_test: None,
                graph: definition,
                inputs: json!({}),
            })
            .await
            .unwrap();

        let cancelled = engine.cancel(&parent.run_id).await.unwrap();
        assert_eq!(cancelled.status, GraphRunStatus::Cancelled);
        let child = engine
            .store()
            .get_run(&child.run_id)
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(child.status, GraphRunStatus::Cancelled);
    }

    #[tokio::test]
    async fn template_runs_enforce_immutable_graph_and_io_contracts() {
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!({"value": "wrong"}))),
            Ok(output(json!({"value": 7}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut definition = graph(vec![tool_node("read", EffectClass::ReadOnly)], Vec::new());
        definition.limits.max_replans = 0;
        let mut template = WorkflowTemplateVersion {
            origin_template: None,
            validation_reports: Vec::new(),
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: "reusable".to_string(),
            version: 1,
            name: "Reusable".to_string(),
            description: String::new(),
            intent: "read a parameter".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
                "additionalProperties": false
            }),
            state_schema: json!({"type": "object"}),
            output_schema: json!({
                "type": "object",
                "properties": {"value": {"type": "integer"}},
                "required": ["value"]
            }),
            graph: definition.clone(),
            tool_schema_hashes: BTreeMap::new(),
            origin_candidate_id: "candidate".to_string(),
            origin_run_ids: vec!["origin".to_string()],
            content_hash: String::new(),
            created_at_ts: 1,
            published_at_ts: 2,
        };
        template.content_hash = template_content_hash(&template).unwrap();
        engine
            .store()
            .create_template_version(template.clone())
            .unwrap();

        let invalid_input = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: None,
                parent_execution_id: None,
                template: Some(TemplateRef {
                    template_id: "reusable".to_string(),
                    version: 1,
                }),
                candidate_test: None,
                graph: definition.clone(),
                inputs: json!({}),
            })
            .await
            .unwrap_err();
        assert!(invalid_input
            .to_string()
            .contains("template input does not satisfy"));

        let mut mismatched = definition.clone();
        mismatched.graph_id = "tampered".to_string();
        let graph_error = engine
            .create_run(GraphRunRequest {
                context: Default::default(),
                run_id: None,
                thread_id: "thread".to_string(),
                parent_run_id: None,
                parent_execution_id: None,
                template: Some(TemplateRef {
                    template_id: "reusable".to_string(),
                    version: 1,
                }),
                candidate_test: None,
                graph: mismatched,
                inputs: json!({"query": "first"}),
            })
            .await
            .unwrap_err();
        assert!(graph_error.to_string().contains("immutable version"));

        let first = engine
            .run(template_request(&template, json!({"query": "first"})))
            .await
            .unwrap();
        assert_eq!(first.status, GraphRunStatus::Failed);
        assert!(first
            .error
            .as_deref()
            .is_some_and(|error| error.contains("template output")));

        let second = engine
            .run(template_request(&template, json!({"query": "second"})))
            .await
            .unwrap();
        assert_eq!(second.status, GraphRunStatus::Completed);
    }

    #[tokio::test]
    async fn subgraph_composes_with_only_the_child_public_output() {
        let executor = Arc::new(QueueExecutor::new([Ok(output(json!({"value": 7})))]));
        let (_tmp, engine) = setup(executor);
        let mut child_graph = graph(
            vec![tool_node("child-work", EffectClass::ReadOnly)],
            Vec::new(),
        );
        child_graph.limits.max_replans = 0;
        let mut template = WorkflowTemplateVersion {
            origin_template: None,
            validation_reports: Vec::new(),
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: "child".to_string(),
            version: 1,
            name: "Child".to_string(),
            description: String::new(),
            intent: "return one value".to_string(),
            input_schema: json!({"type": "object"}),
            state_schema: json!({"type": "object"}),
            output_schema: json!({
                "type": "object",
                "properties": {"value": {"type": "integer"}},
                "required": ["value"]
            }),
            graph: child_graph,
            tool_schema_hashes: BTreeMap::new(),
            origin_candidate_id: "candidate-child".to_string(),
            origin_run_ids: vec!["origin".to_string()],
            content_hash: String::new(),
            created_at_ts: 1,
            published_at_ts: 2,
        };
        template.content_hash = template_content_hash(&template).unwrap();
        engine.store().create_template_version(template).unwrap();

        let subgraph = GraphNode {
            node_id: "invoke-child".to_string(),
            kind: NodeKind::Subgraph {
                template_id: "child".to_string(),
                version: 1,
            },
            effect_class: EffectClass::NonIdempotentWrite,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        };
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![subgraph], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(
            run.state.pointer("/nodes/invoke-child"),
            Some(&json!({"value": 7}))
        );
        assert!(run.state.pointer("/nodes/invoke-child/state").is_none());
        let parent_execution = engine
            .store()
            .list_node_executions(&run.run_id)
            .unwrap()
            .into_iter()
            .find(|execution| execution.value.node_id == "invoke-child")
            .unwrap()
            .value;
        let child = engine
            .store()
            .list_runs(usize::MAX)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.value.parent_run_id.as_deref() == Some(run.run_id.as_str()))
            .unwrap()
            .value;
        assert_eq!(
            child.parent_execution_id.as_deref(),
            Some(parent_execution.execution_id.as_str())
        );
    }

    #[test]
    fn retry_backoff_is_exponential_and_bounded() {
        let policy = RetryPolicy {
            max_attempts: 8,
            initial_backoff_ms: 100,
            max_backoff_ms: Some(250),
        };
        assert_eq!(retry_backoff(&policy, 1), Duration::ZERO);
        assert_eq!(retry_backoff(&policy, 2), Duration::from_millis(100));
        assert_eq!(retry_backoff(&policy, 3), Duration::from_millis(200));
        assert_eq!(retry_backoff(&policy, 4), Duration::from_millis(250));
        assert_eq!(retry_backoff(&policy, u32::MAX), Duration::from_millis(250));
    }

    #[test]
    fn durable_run_state_budget_is_enforced() {
        let state = Value::String("x".repeat(MAX_RUN_STATE_BYTES + 1));
        assert!(ensure_run_state_bound(&state)
            .unwrap_err()
            .to_string()
            .contains("durable graph state"));
    }

    #[test]
    fn external_idempotency_keys_are_stable_per_effect_but_distinct_across_runs() {
        let first_effect = stable_effect_key("run-one", 1, "writer");
        let second_effect = stable_effect_key("run-two", 1, "writer");
        let first = scoped_idempotency_key(&first_effect, "business-operation");
        assert_eq!(
            first,
            scoped_idempotency_key(&first_effect, "business-operation")
        );
        assert_ne!(
            first,
            scoped_idempotency_key(&second_effect, "business-operation")
        );
    }

    #[tokio::test]
    async fn executes_graph_at_the_128_node_ceiling() {
        let (_tmp, engine) = setup(Arc::new(QueueExecutor::new([])));
        let nodes = (0..128)
            .map(|index| tool_node(&format!("node-{index}"), EffectClass::Pure))
            .collect::<Vec<_>>();
        let edges = (1..128)
            .map(|index| {
                edge(
                    &format!("edge-{index}"),
                    &format!("node-{}", index - 1),
                    &format!("node-{index}"),
                )
            })
            .collect::<Vec<_>>();

        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(nodes, edges),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(
            engine
                .store()
                .list_node_executions(&run.run_id)
                .unwrap()
                .len(),
            128
        );
    }

    fn expansion_graph() -> GraphDefinition {
        let expand = GraphNode {
            node_id: "expand".to_string(),
            kind: NodeKind::Expand {
                items: ValueBinding::Input {
                    pointer: "/items".to_string(),
                },
                item_name: "item".to_string(),
                max_items: 16,
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        };
        let mut worker = tool_node("worker", EffectClass::ReadOnly);
        worker.input_bindings = vec![NodeInputBinding {
            target_pointer: String::new(),
            value: ValueBinding::ExpansionItem {
                item_name: "item".to_string(),
                pointer: String::new(),
            },
        }];
        graph(
            vec![expand, worker],
            vec![edge("expand-worker", "expand", "worker")],
        )
    }

    fn template_request(template: &WorkflowTemplateVersion, inputs: Value) -> GraphRunRequest {
        GraphRunRequest {
            context: Default::default(),
            run_id: None,
            thread_id: "thread".to_string(),
            parent_run_id: None,
            parent_execution_id: None,
            template: Some(TemplateRef {
                template_id: template.template_id.clone(),
                version: template.version,
            }),
            candidate_test: None,
            graph: template.graph.clone(),
            inputs,
        }
    }
    struct ContextPlannerFixture {
        initial: GraphDefinition,
        replacement: GraphDefinition,
        evidence_node: String,
        only_run: Option<String>,
        seen: StdMutex<Vec<ReplanRequest>>,
    }

    #[async_trait]
    impl GraphPlanner for ContextPlannerFixture {
        async fn plan(&self, _: InitialPlanRequest) -> Result<GraphDefinition, GraphPlannerError> {
            Ok(self.initial.clone())
        }
        async fn replan(&self, request: ReplanRequest) -> Result<ReplanResult, GraphPlannerError> {
            self.seen.lock().unwrap().push(request);
            Ok(ReplanResult {
                graph: self.replacement.clone(),
                explanation: "adjust remaining work for the changed context".into(),
            })
        }
        async fn consider_update(
            &self,
            request: ReplanRequest,
        ) -> Result<Option<ReplanResult>, GraphPlannerError> {
            let selected_run = self
                .only_run
                .as_ref()
                .is_none_or(|run| request.current_plan.run_id == *run);
            let change = request.current_plan.revision == 1
                && selected_run
                && request.completed_executions.iter().any(|execution| {
                    execution.node_id == self.evidence_node
                        && execution.status == NodeExecutionStatus::Succeeded
                });
            self.seen.lock().unwrap().push(request);
            Ok(change.then(|| ReplanResult {
                graph: self.replacement.clone(),
                explanation: "new evidence requires an extra validation step".into(),
            }))
        }
    }

    struct RecordingExecutor(StdMutex<Vec<String>>);
    #[async_trait]
    impl GraphNodeExecutor for RecordingExecutor {
        async fn execute(
            &self,
            request: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.0.lock().unwrap().push(request.node.node_id);
            Ok(output(json!({"observed":true})))
        }
    }

    fn fixture_planner(
        initial: GraphDefinition,
        replacement: GraphDefinition,
        evidence_node: &str,
        only_run: Option<&str>,
    ) -> Arc<ContextPlannerFixture> {
        Arc::new(ContextPlannerFixture {
            initial,
            replacement,
            evidence_node: evidence_node.into(),
            only_run: only_run.map(str::to_owned),
            seen: StdMutex::new(Vec::new()),
        })
    }

    async fn fake_write_contract(engine: &GraphEngine) {
        engine
            .set_tool_contracts(vec![ToolContract {
                name: "fake".into(),
                feature: crate::features::FeatureId::new("test/fake").unwrap(),
                description: "test write".into(),
                input_schema: json!({"type":"object"}),
                output_schema: json!({}),
                schema_hash: None,
                effect_class: EffectClass::NonIdempotentWrite,
                supports_idempotency: false,
            }])
            .await;
    }

    async fn fake_read_contract(engine: &GraphEngine) {
        engine
            .set_tool_contracts(vec![ToolContract {
                name: "fake".into(),
                feature: crate::features::FeatureId::new("test/fake").unwrap(),
                description: "test read".into(),
                input_schema: json!({}),
                output_schema: json!({}),
                schema_hash: None,
                effect_class: EffectClass::ReadOnly,
                supports_idempotency: false,
            }])
            .await;
    }

    #[tokio::test]
    async fn snapshot_changes_suspend_single_steps_before_context_replanning() {
        for change_features in [false, true] {
            let initial = graph(vec![restricted_node("initial")], vec![]);
            let replacement = graph(vec![restricted_node("changed")], vec![]);
            let planner = fixture_planner(initial.clone(), replacement, "never", None);
            let executor = Arc::new(RecordingExecutor(StdMutex::new(Vec::new())));
            let (_tmp, base) = setup(executor.clone());
            let mut engine = base.with_planner(planner.clone());
            let run = engine
                .create_run(GraphRunRequest::new("thread", initial, json!({})))
                .await
                .unwrap();
            engine
                .update_constraints(&run.run_id, 0, vec!["new owner constraint".into()])
                .await
                .unwrap();
            if change_features {
                engine =
                    engine.with_feature_snapshot(Arc::new(crate::features::standard_snapshot()));
            } else {
                engine
                    .set_tool_contracts(vec![tool_contract("new", "new topology")])
                    .await;
            }
            let suspended = engine.step(&run.run_id).await.unwrap();
            assert_eq!(suspended.status, GraphRunStatus::Suspended);
            assert_eq!(suspended.active_plan_revision, 1);
            assert_eq!(suspended.context.constraint_revision, 1);
            assert!(suspended.context.pending_change.is_some());
            assert_eq!(
                suspended.suspension.unwrap().reason,
                if change_features {
                    GraphSuspensionReason::FeatureUnavailable
                } else {
                    GraphSuspensionReason::IncompatibleTool
                }
            );
            assert!(planner.seen.lock().unwrap().is_empty());
            assert!(executor.0.lock().unwrap().is_empty());
            assert!(engine
                .store()
                .list_node_executions(&run.run_id)
                .unwrap()
                .is_empty());

            if change_features {
                engine = engine.with_feature_snapshot(Arc::new(FeatureSnapshot::default()));
            } else {
                engine.set_tool_contracts(Vec::new()).await;
            }
            engine.resume(&run.run_id).await.unwrap();
            let replanned = engine.step(&run.run_id).await.unwrap();
            assert_eq!(replanned.active_plan_revision, 2);
            assert_eq!(replanned.feature_digest, run.feature_digest);
            assert_eq!(replanned.tool_snapshot_digest, run.tool_snapshot_digest);
            let seen = planner.seen.lock().unwrap();
            let planner_run = seen[0].run.as_ref().unwrap();
            assert_eq!(planner_run.profile_id, run.profile_id);
            assert_eq!(planner_run.profile_revision, run.profile_revision);
            assert_eq!(planner_run.feature_digest, run.feature_digest);
            assert_eq!(planner_run.run_id, run.run_id);
            assert!(matches!(
                seen[0].cause,
                ReplanCause::UserConstraints { revision: 1 }
            ));
        }
    }

    #[tokio::test]
    async fn replan_regression_reopen_assesses_success_before_downstream_write() {
        let observe = restricted_node("observe");
        let write = tool_node("write", EffectClass::NonIdempotentWrite);
        let initial = graph(
            vec![observe.clone(), write.clone()],
            vec![edge("observe-write", "observe", "write")],
        );
        let replacement = graph(
            vec![observe, restricted_node("validate"), write],
            vec![
                edge("observe-validate", "observe", "validate"),
                edge("validate-write", "validate", "write"),
            ],
        );
        let planner = fixture_planner(initial.clone(), replacement, "observe", None);
        let executor = Arc::new(RecordingExecutor(StdMutex::new(Vec::new())));
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store");
        let (run_id, execution_id) = {
            let engine = engine_at(&path, executor.clone()).with_planner(planner.clone());
            fake_write_contract(&engine).await;
            let run = engine
                .create_run(GraphRunRequest::new("thread", initial, json!({})))
                .await
                .unwrap();
            let attempt = start_attempt(&engine, &run.run_id).await;
            let DispatchResult::Completed(observation) = engine.dispatch(&attempt).await else {
                panic!("observation must succeed before the restart");
            };
            let current = engine.store().get_run(&run.run_id).unwrap().unwrap();
            // Stop at the durable success checkpoint, before step assesses evidence.
            let pending = engine
                .finish_success(current, &attempt, observation, None, false)
                .unwrap();
            assert_eq!(pending.status, GraphRunStatus::Running);
            assert_eq!(pending.ready_node_ids, vec!["write"]);
            assert!(pending.running_node_id.is_none());
            assert!(planner.seen.lock().unwrap().is_empty());
            (run.run_id, attempt.execution.execution_id)
        };

        // The first engine and every GraphStore handle are dropped before reopening.
        let engine = engine_at(&path, executor.clone()).with_planner(planner.clone());
        fake_write_contract(&engine).await;
        let persisted = engine.store().get_run(&run_id).unwrap().unwrap().value;
        assert_eq!(
            persisted.context.pending_evidence.as_deref(),
            Some(execution_id.as_str())
        );
        let executions = engine.store().list_node_executions(&run_id).unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].value.execution_id, execution_id);
        assert_eq!(executions[0].value.status, NodeExecutionStatus::Succeeded);
        let recovery = engine.recover_incomplete().await.unwrap();
        assert_eq!(recovery.resumable_run_ids, vec![run_id.clone()]);
        {
            let lock = engine.run_lock(&run_id).await;
            let _guard = lock.lock().await;
            assert!(engine.start_next_attempt(&run_id).unwrap().is_none());
        }
        assert!(engine.store().list_effects(&run_id).unwrap().is_empty());
        let assessed = engine.step(&run_id).await.unwrap();
        assert_eq!(assessed.active_plan_revision, 2);
        assert_eq!(assessed.ready_node_ids, vec!["validate"]);
        assert!(assessed.context.pending_evidence.is_none());
        assert_eq!(*executor.0.lock().unwrap(), vec!["observe"]);
        {
            let seen = planner.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(
                seen[0].cause,
                ReplanCause::NewEvidence {
                    execution_id: execution_id.clone(),
                    sources: Vec::new(),
                }
            );
            assert_eq!(
                seen[0].completed_executions,
                vec![executions[0].value.clone()]
            );
            assert!(seen[0].observations.iter().any(|observation| {
                observation.kind == "newEvidence"
                    && observation.node_id.as_deref() == Some("observe")
                    && observation.data == json!({"observed": true})
            }));
        }

        let completed = engine.run_to_completion(&run_id).await.unwrap();
        assert_eq!(completed.status, GraphRunStatus::Completed);
        assert_eq!(
            *executor.0.lock().unwrap(),
            vec!["observe", "validate", "write"]
        );
        let events = engine
            .store()
            .list_events(&run_id, None, usize::MAX)
            .unwrap();
        let replanned = events
            .iter()
            .find(|event| event.value.kind == RunEventKind::Replanned)
            .unwrap();
        let write_started = events
            .iter()
            .find(|event| {
                event.value.kind == RunEventKind::NodeStarted
                    && event.value.payload["nodeId"] == "write"
            })
            .unwrap();
        assert!(replanned.value.sequence < write_started.value.sequence);
        let effects = engine.store().list_effects(&run_id).unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].value.status, EffectReceiptStatus::Committed);
    }

    #[tokio::test]
    async fn replan_regression_subgraph_returns_active_child_terminal_output() {
        let initial_node = restricted_node("child-initial");
        let initial = graph(vec![initial_node.clone()], Vec::new());
        let replacement = graph(
            vec![initial_node, restricted_node("child-active")],
            vec![edge("new-terminal", "child-initial", "child-active")],
        );
        let planner = fixture_planner(initial.clone(), replacement.clone(), "child-initial", None);
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!({"value": 7}))),
            Ok(output(json!({"value": 99}))),
        ]));
        let (_tmp, base) = setup(executor);
        let engine = base.with_planner(planner.clone());
        let mut template = WorkflowTemplateVersion {
            origin_template: None,
            validation_reports: Vec::new(),
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: "evolving-child".into(),
            version: 1,
            name: "Evolving child".into(),
            description: String::new(),
            intent: "return the result after assessing evidence".into(),
            input_schema: json!({"type": "object"}),
            state_schema: json!({"type": "object"}),
            output_schema: json!({
                "type": "object",
                "properties": {"value": {"type": "integer"}},
                "required": ["value"],
                "additionalProperties": false
            }),
            graph: initial,
            tool_schema_hashes: BTreeMap::new(),
            origin_candidate_id: "seed".into(),
            origin_run_ids: vec!["seed-run".into()],
            content_hash: String::new(),
            created_at_ts: 1,
            published_at_ts: 2,
        };
        template.content_hash = template_content_hash(&template).unwrap();
        engine
            .store()
            .create_template_version(template.clone())
            .unwrap();
        let mut subgraph = restricted_node("invoke-child");
        subgraph.kind = NodeKind::Subgraph {
            template_id: template.template_id.clone(),
            version: template.version,
        };
        subgraph.effect_class = EffectClass::NonIdempotentWrite;
        let parent = engine
            .run(GraphRunRequest::new(
                "thread",
                graph(vec![subgraph], Vec::new()),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(parent.status, GraphRunStatus::Completed);
        assert_eq!(parent.active_plan_revision, 1);
        let executions = engine.store().list_node_executions(&parent.run_id).unwrap();
        assert_eq!(executions.len(), 1);
        let parent_execution = &executions[0].value;
        assert_eq!(parent_execution.child_run_ids.len(), 1);
        let child = engine
            .store()
            .get_run(&parent_execution.child_run_ids[0])
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(child.status, GraphRunStatus::Completed);
        assert_eq!(
            child.parent_execution_id.as_deref(),
            Some(parent_execution.execution_id.as_str())
        );
        assert_eq!(child.active_plan_revision, 2);
        assert_eq!(child.replan_count, 1);
        assert_eq!(child.context.constraint_revision, 0);
        assert_eq!(child.state["nodes"]["child-initial"], json!({"value": 7}));
        assert_eq!(child.state["nodes"]["child-active"], json!({"value": 99}));
        let plans = engine.store().list_plans(&child.run_id).unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[1].value.graph, replacement);
        let child_executions = engine.store().list_node_executions(&child.run_id).unwrap();
        assert_eq!(child_executions.len(), 2);
        let observed = child_executions
            .iter()
            .find(|entry| entry.value.node_id == "child-initial")
            .unwrap();
        assert!(
            matches!(&plans[1].value.reason, PlanRevisionReason::ContextChange {
            cause: ReplanCause::NewEvidence { execution_id, .. }, ..
        } if execution_id == &observed.value.execution_id)
        );
        assert!(planner.seen.lock().unwrap().iter().any(|request| {
            request.current_plan.run_id == child.run_id
                && request.current_plan.revision == 1
                && request.failed_execution.is_none()
                && matches!(request.cause, ReplanCause::NewEvidence { .. })
        }));
        assert_eq!(parent_execution.output, Some(json!({"value": 99})));
        assert_eq!(parent.state["nodes"]["invoke-child"], json!({"value": 99}));
        assert_eq!(
            engine
                .store()
                .get_template_version(&template.template_id, 1)
                .unwrap()
                .unwrap()
                .value,
            template
        );
    }

    #[tokio::test]
    async fn replan_regression_equal_write_expand_items_each_commit_once() {
        let mut initial = expansion_graph();
        initial
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "worker")
            .unwrap()
            .effect_class = EffectClass::NonIdempotentWrite;
        let planner = fixture_planner(initial.clone(), initial.clone(), "worker", None);
        let executor = Arc::new(RecordingExecutor(StdMutex::new(Vec::new())));
        let (_tmp, base) = setup(executor.clone());
        let engine = base.with_planner(planner);
        fake_write_contract(&engine).await;
        let item = json!({"destination": "same", "amount": 5});
        let run = engine
            .create_run(GraphRunRequest::new(
                "thread",
                initial,
                json!({"items": [item.clone(), item.clone()]}),
            ))
            .await
            .unwrap();
        engine.step(&run.run_id).await.unwrap();
        let replanned = engine.step(&run.run_id).await.unwrap();
        assert_eq!(replanned.status, GraphRunStatus::Running);
        assert_eq!(replanned.active_plan_revision, 2);
        assert_eq!(replanned.replan_count, 1);
        assert_eq!(*executor.0.lock().unwrap(), vec!["worker"]);
        let remaining = peek_expansion_work(&replanned.state, "worker")
            .unwrap()
            .unwrap();
        assert_eq!(remaining.index, 1);
        assert_eq!(remaining.item, item);
        let completed = engine.run_to_completion(&run.run_id).await.unwrap();
        assert_eq!(completed.status, GraphRunStatus::Completed);
        assert_eq!(completed.active_plan_revision, 2);
        assert_eq!(
            completed.state["nodes"]["worker"],
            json!([{"observed": true}, {"observed": true}])
        );
        assert_eq!(*executor.0.lock().unwrap(), vec!["worker", "worker"]);
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .filter(|entry| entry.value.node_id == "expand")
                .count(),
            1
        );
        let mut writes = executions
            .iter()
            .filter(|entry| entry.value.node_id == "worker")
            .collect::<Vec<_>>();
        writes.sort_by_key(|entry| entry.value.expansion.as_ref().unwrap().index);
        assert_eq!(writes.len(), 2);
        for (index, entry) in writes.iter().enumerate() {
            let execution = &entry.value;
            assert_eq!(execution.status, NodeExecutionStatus::Succeeded);
            assert_eq!(execution.plan_revision, index as u32 + 1);
            assert_eq!(execution.attempt, 1);
            assert_eq!(execution.input, item);
            assert_eq!(
                execution.expansion,
                Some(ExpansionExecution {
                    source_node_id: "expand".into(),
                    item_name: "item".into(),
                    index,
                    total: 2,
                    item: item.clone(),
                    attempt: 1,
                })
            );
            let effect = engine
                .store()
                .get_effect(&run.run_id, execution.effect_key.as_deref().unwrap())
                .unwrap()
                .unwrap()
                .value;
            assert_eq!(effect.status, EffectReceiptStatus::Committed);
            assert_eq!(effect.plan_revision, execution.plan_revision);
        }
        assert_eq!(writes[0].value.input_hash, writes[1].value.input_hash);
        assert_ne!(writes[0].value.effect_key, writes[1].value.effect_key);
        assert_eq!(engine.store().list_effects(&run.run_id).unwrap().len(), 2);
        let plan = engine
            .store()
            .get_plan(&run.run_id, 2)
            .unwrap()
            .unwrap()
            .value;
        assert!(matches!(plan.reason, PlanRevisionReason::ContextChange {
            cause: ReplanCause::NewEvidence { execution_id, .. }, ..
        } if execution_id == writes[0].value.execution_id));
        let again = engine.run_to_completion(&run.run_id).await.unwrap();
        assert_eq!(again.status, GraphRunStatus::Completed);
        assert_eq!(*executor.0.lock().unwrap(), vec!["worker", "worker"]);
        assert_eq!(
            engine.store().list_node_executions(&run.run_id).unwrap(),
            executions
        );
    }

    #[tokio::test]
    async fn replan_regression_partial_expand_preserves_success_and_runs_missing_items() {
        let initial = expansion_graph();
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!("A"))),
            Err(NodeExecutionFailure::permanent(
                "missing",
                "retry remaining items",
            )),
            Ok(output(json!("B"))),
            Ok(output(json!("C"))),
        ]));
        let (_tmp, base) = setup(executor);
        let engine = base.with_planner(fixture_planner(
            initial.clone(),
            initial.clone(),
            "never",
            None,
        ));
        fake_read_contract(&engine).await;
        let run = engine
            .run(GraphRunRequest::new(
                "thread",
                initial,
                json!({"items":["a","b","c"]}),
            ))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(run.state["nodes"]["worker"], json!(["A", "B", "C"]));
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .filter(|entry| entry.value.node_id == "worker")
                .count(),
            4
        );
        assert_eq!(
            executions
                .iter()
                .filter(|entry| entry.value.node_id == "worker"
                    && entry
                        .value
                        .expansion
                        .as_ref()
                        .is_some_and(|item| item.index == 0))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn replan_regression_constraints_replace_a_partial_batch_frontier() {
        let initial = expansion_graph();
        let executor = Arc::new(QueueExecutor::new([
            Ok(output(json!("A"))),
            Ok(output(json!("B"))),
            Ok(output(json!("C"))),
        ]));
        let (_tmp, base) = setup(executor);
        let engine = base.with_planner(fixture_planner(
            initial.clone(),
            initial.clone(),
            "never",
            None,
        ));
        fake_read_contract(&engine).await;
        let run = engine
            .create_run(GraphRunRequest::new(
                "thread",
                initial,
                json!({"items":["a","b","c"]}),
            ))
            .await
            .unwrap();
        engine.step(&run.run_id).await.unwrap();
        engine.step(&run.run_id).await.unwrap();
        engine
            .update_constraints(&run.run_id, 0, vec!["use the available evidence".into()])
            .await
            .unwrap();
        let run = engine.run_to_completion(&run.run_id).await.unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(run.active_plan_revision, 2);
        assert_eq!(run.state["nodes"]["worker"], json!(["A", "B", "C"]));
    }

    #[tokio::test]
    async fn replan_regression_shortening_to_a_retained_terminal_completes() {
        let done = restricted_node("done");
        let initial = graph(
            vec![done.clone(), restricted_node("unnecessary")],
            vec![edge("old", "done", "unnecessary")],
        );
        let replacement = graph(vec![done], vec![]);
        let executor = Arc::new(RecordingExecutor(StdMutex::new(Vec::new())));
        let (_tmp, base) = setup(executor.clone());
        let engine = base.with_planner(fixture_planner(initial.clone(), replacement, "done", None));
        let run = engine
            .run(GraphRunRequest::new("thread", initial, json!({})))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(run.active_plan_revision, 2);
        assert_eq!(*executor.0.lock().unwrap(), vec!["done"]);
    }

    #[tokio::test]
    async fn replan_regression_cancel_before_evidence_read_prevents_new_actions() {
        let initial = graph(vec![restricted_node("observe")], vec![]);
        let replacement = graph(
            vec![restricted_node("observe"), restricted_node("extra")],
            vec![edge("more", "observe", "extra")],
        );
        let planner = fixture_planner(initial.clone(), replacement, "observe", None);
        let (_tmp, base) = setup(Arc::new(QueueExecutor::new([])));
        let engine = base.with_planner(planner.clone());
        let run = engine
            .create_run(GraphRunRequest::new("thread", initial, json!({})))
            .await
            .unwrap();
        let attempt = start_attempt(&engine, &run.run_id).await;
        let current = engine.store().get_run(&run.run_id).unwrap().unwrap();
        let pending = engine
            .finish_success(
                current,
                &attempt,
                output(json!({"observed":true})),
                None,
                false,
            )
            .unwrap();
        assert_eq!(pending.status, GraphRunStatus::Running);
        assert!(pending.context.pending_evidence.is_some());
        let cancelled = engine.cancel(&run.run_id).await.unwrap();
        assert_eq!(cancelled.status, GraphRunStatus::Cancelled);
        assert!(engine
            .consider_evidence(&pending, &attempt.execution.execution_id)
            .await
            .unwrap()
            .is_none());
        assert_eq!(engine.store().list_plans(&run.run_id).unwrap().len(), 1);
        assert!(planner.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replan_regression_stale_transitive_context_blocks_activation_and_dispatch() {
        use mmdb::context::{InformationKind, ObjectInput, TypeDefinition};
        use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope, TemporalFacts};
        let temp = tempfile::tempdir().unwrap();
        let database =
            Arc::new(MemoryDatabase::create_context(temp.path().join("context")).unwrap());
        let runtime = Arc::new(
            crate::runtime::store::RuntimeStore::open(temp.path().join("runtime")).unwrap(),
        );
        let context =
            crate::runtime::context::ContextCoordinator::new(database.clone(), runtime.clone())
                .unwrap();
        let access_run = crate::runtime::run::RunContext::chat(
            "planning-context",
            &crate::features::FeatureSnapshot::default(),
        );
        let original = context
            .append(
                &access_run,
                "initial-evidence".into(),
                mmdb::context::HistoryKind::UserMessage,
                json!("original evidence"),
            )
            .await
            .unwrap();
        let store = database
            .context(context.access(Some(&access_run), Actor::System))
            .unwrap();
        let kind = store
            .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
            .unwrap()
            .pin;
        let make = |source, text: &str| ObjectInput {
            type_pin: kind.clone(),
            scope: Scope::Personal,
            properties: BTreeMap::from([("text".into(), json!(text))]),
            sources: vec![source],
            information: InformationKind::Observation,
            temporal: TemporalFacts::observed_at(1),
        };
        let upstream = store
            .save_object(OperationId::new(), make(original.pin.clone(), "upstream"))
            .unwrap()
            .pin;
        let dependent = store
            .save_object(OperationId::new(), make(upstream.clone(), "dependent"))
            .unwrap()
            .pin;
        let executor = Arc::new(RecordingExecutor(StdMutex::new(Vec::new())));
        let engine =
            GraphEngine::new(GraphStore::new(runtime), executor.clone()).with_context(context);
        let mut request = GraphRunRequest::new(
            "planning-context",
            graph(vec![restricted_node("work")], vec![]),
            json!({}),
        );
        request.context.references = vec![dependent.clone()];
        let run = engine.create_run(request.clone()).await.unwrap();
        store
            .revise_object(OperationId::new(), upstream, make(original.pin, "changed"))
            .unwrap();
        assert!(
            store.read(&dependent).is_ok(),
            "historical reads stay available"
        );
        assert!(
            engine.create_run(request).await.is_err(),
            "stale initial plans cannot activate"
        );
        let failed = engine.step(&run.run_id).await.unwrap();
        assert_eq!(failed.status, GraphRunStatus::Failed);
        assert!(
            executor.0.lock().unwrap().is_empty(),
            "stale context must fail before executor dispatch"
        );
    }

    #[tokio::test]
    async fn evidence_replan_retains_completed_write_and_allows_a_distinct_new_action() {
        let write = tool_node("write", EffectClass::NonIdempotentWrite);
        let initial = graph(
            vec![write.clone(), restricted_node("finish")],
            vec![edge("first", "write", "finish")],
        );
        let replacement = graph(
            vec![
                write,
                tool_node("different-write", EffectClass::NonIdempotentWrite),
                restricted_node("finish"),
            ],
            vec![
                edge("extra", "write", "different-write"),
                edge("finish", "different-write", "finish"),
            ],
        );
        let planner = fixture_planner(initial.clone(), replacement, "write", None);
        let executor = Arc::new(RecordingExecutor(StdMutex::new(Vec::new())));
        let (tmp, base) = setup(executor.clone());
        let engine = base.with_planner(planner.clone());
        fake_write_contract(&engine).await;
        let run = engine
            .run(GraphRunRequest::new("thread", initial, json!({})))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Completed);
        assert_eq!(run.active_plan_revision, 2);
        assert_eq!(
            *executor.0.lock().unwrap(),
            vec!["write", "different-write", "finish"]
        );
        let plans = engine.store().list_plans(&run.run_id).unwrap();
        assert!(matches!(
            plans[1].value.reason,
            PlanRevisionReason::ContextChange {
                cause: super::super::model::ReplanCause::NewEvidence { .. },
                ..
            }
        ));
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(
            executions
                .iter()
                .filter(|execution| execution.value.node_id == "write")
                .count(),
            1
        );
        assert_eq!(
            planner.seen.lock().unwrap()[0].completed_executions[0].plan_revision,
            1
        );
        assert!(tmp.path().exists());
    }

    #[tokio::test]
    async fn renaming_a_completed_write_cannot_replay_its_same_tool_and_input() {
        let write = tool_node("write", EffectClass::NonIdempotentWrite);
        let initial = graph(
            vec![write.clone(), restricted_node("finish")],
            vec![edge("first", "write", "finish")],
        );
        let mut renamed = write;
        renamed.node_id = "renamed".into();
        let replacement = graph(
            vec![renamed, restricted_node("finish")],
            vec![edge("renamed", "renamed", "finish")],
        );
        let planner = fixture_planner(initial.clone(), replacement, "write", None);
        let executor = Arc::new(RecordingExecutor(StdMutex::new(Vec::new())));
        let (_tmp, base) = setup(executor.clone());
        let engine = base.with_planner(planner);
        fake_write_contract(&engine).await;
        let run = engine
            .run(GraphRunRequest::new("thread", initial, json!({})))
            .await
            .unwrap();
        assert_eq!(run.status, GraphRunStatus::Failed);
        assert_eq!(*executor.0.lock().unwrap(), vec!["write"]);
        assert!(engine
            .store()
            .list_node_executions(&run.run_id)
            .unwrap()
            .iter()
            .any(|execution| execution.value.error_code.as_deref()
                == Some("completed_effect_replay")));
    }

    #[tokio::test]
    async fn a_new_user_constraint_discards_the_in_flight_planner_reply() {
        let initial = graph(vec![restricted_node("initial")], vec![]);
        let replacement = graph(vec![restricted_node("changed")], vec![]);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (_tmp, base) = setup(Arc::new(QueueExecutor::new([])));
        let engine = base.with_planner(Arc::new(GatePlanner {
            initial: initial.clone(),
            replacement,
            started: started.clone(),
            release: release.clone(),
        }));
        let run = engine
            .create_run(GraphRunRequest::new("thread", initial, json!({})))
            .await
            .unwrap();
        engine
            .update_constraints(&run.run_id, 0, vec!["first constraint".into()])
            .await
            .unwrap();
        let pending = tokio::spawn({
            let engine = engine.clone();
            let id = run.run_id.clone();
            async move { engine.step(&id).await }
        });
        started.notified().await;
        engine
            .update_constraints(&run.run_id, 1, vec!["latest constraint".into()])
            .await
            .unwrap();
        assert!(engine
            .update_constraints(&run.run_id, 1, vec!["stale overwrite".into()])
            .await
            .is_err());
        release.notify_one();
        let stale = pending.await.unwrap().unwrap();
        assert_eq!(stale.active_plan_revision, 1);
        assert_eq!(stale.replan_count, 0);
        assert_eq!(stale.context.constraints, vec!["latest constraint"]);
        release.notify_one();
        let activated = engine.step(&run.run_id).await.unwrap();
        assert_eq!(activated.active_plan_revision, 2);
        assert_eq!(activated.context.constraint_revision, 2);
        assert!(activated.context.pending_change.is_none());
        let plan = engine
            .store()
            .get_plan(&run.run_id, 2)
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(plan.constraint_revision, 2);
        assert!(matches!(
            plan.reason,
            PlanRevisionReason::ContextChange {
                cause: super::super::model::ReplanCause::UserConstraints { revision: 2 },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn template_invocations_evolve_independently_and_save_validated_new_version() {
        use super::super::templates::{DraftCandidateRequest, PromotionRequest, TemplateManager};
        let initial = graph(vec![restricted_node("observe")], vec![]);
        let replacement = graph(
            vec![restricted_node("observe"), restricted_node("validate")],
            vec![edge("validation", "observe", "validate")],
        );
        let planner = fixture_planner(
            initial.clone(),
            replacement.clone(),
            "observe",
            Some("improved-run"),
        );
        let (_tmp, base) = setup(Arc::new(QueueExecutor::new([])));
        let engine = base.with_planner(planner);
        let mut template = WorkflowTemplateVersion {
            origin_template: None,
            validation_reports: Vec::new(),
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: "research-template".into(),
            version: 1,
            name: "Research".into(),
            description: "Initial workflow".into(),
            intent: "research".into(),
            input_schema: json!({"type":"object"}),
            state_schema: json!({}),
            output_schema: json!({}),
            graph: initial.clone(),
            tool_schema_hashes: BTreeMap::new(),
            origin_candidate_id: "seed".into(),
            origin_run_ids: vec!["seed-run".into()],
            content_hash: String::new(),
            created_at_ts: 1,
            published_at_ts: 1,
        };
        template.content_hash = template_content_hash(&template).unwrap();
        engine
            .store()
            .create_template_version(template.clone())
            .unwrap();
        let reference = TemplateRef {
            template_id: template.template_id.clone(),
            version: 1,
        };
        let mut request = GraphRunRequest::new("thread", initial.clone(), json!({}));
        request.run_id = Some("improved-run".into());
        request.template = Some(reference.clone());
        let first = engine.create_run(request).await.unwrap();
        let mut second = GraphRunRequest::new("other-thread", initial, json!({}));
        second.template = Some(reference.clone());
        let second = engine.create_run(second).await.unwrap();
        let improved = engine.run_to_completion(&first.run_id).await.unwrap();
        assert_eq!(improved.status, GraphRunStatus::Completed);
        assert_eq!(improved.active_plan_revision, 2);
        assert_eq!(
            engine
                .store()
                .get_run(&second.run_id)
                .unwrap()
                .unwrap()
                .value
                .active_plan_revision,
            1
        );
        let manager = TemplateManager::new(engine.store().clone());
        let draft = manager
            .create_draft_from_successful_run(DraftCandidateRequest::new(
                "improvement",
                &improved.run_id,
                "validate contradictory evidence",
                10,
            ))
            .unwrap();
        assert_eq!(draft.value.origin_template, Some(reference.clone()));
        let prepared = manager
            .prepare_candidate_test_run("improvement", &json!({}))
            .unwrap();
        let mut test_request = GraphRunRequest::new("validation-thread", prepared.graph, json!({}));
        test_request.candidate_test = Some(prepared.provenance);
        let tested = engine.run(test_request).await.unwrap();
        assert_eq!(tested.status, GraphRunStatus::Completed);
        let validated = manager
            .validate_candidate("improvement", draft.revision, vec![tested.run_id], 20)
            .unwrap();
        let promoted = manager
            .promote_candidate(PromotionRequest {
                candidate_id: "improvement".into(),
                expected_candidate_revision: validated.revision,
                template_id: reference.template_id.clone(),
                name: "Research".into(),
                description: "Validated improvement".into(),
                now_ts: 30,
            })
            .unwrap();
        assert_eq!(promoted.version.value.version, 2);
        assert_eq!(promoted.version.value.origin_template, Some(reference));
        assert!(!promoted.version.value.validation_reports.is_empty());
        assert_eq!(
            engine
                .store()
                .get_template_version("research-template", 1)
                .unwrap()
                .unwrap()
                .value,
            template
        );
        assert_eq!(
            engine
                .run_to_completion(&second.run_id)
                .await
                .unwrap()
                .active_plan_revision,
            1
        );
        assert_eq!(promoted.version.value.graph, replacement);
    }
}
