use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;

use super::binding::{
    build_node_input, evaluate_predicate, record_node_output, resolve_value, stable_effect_key,
    stable_hash, BindingContext,
};
use super::executor::{
    GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
};
use super::frontier::*;
use super::journal::{CasWrite, GraphStore, Stored};
use super::model::{
    EffectClass, EffectReceipt, EffectReceiptStatus, GraphDefinition, GraphRun, GraphRunStatus,
    GraphSuspension, GraphSuspensionReason, NodeExecution, NodeExecutionStatus, NodeKind,
    PlanRevision, PlanRevisionReason, RunEvent, RunEventKind, GRAPH_SCHEMA_VERSION,
};
use super::planner::{
    GraphPlanner, InitialPlanRequest, PlannerObservation, ReplanRequest, ToolContract,
};
use super::runtime_executor::{
    bounded_output, child_node_output, leaf_action, post_dispatch_failure, validate_tool_output_schema,
    MAX_NODE_OUTPUT_BYTES,
};
use super::validator::validate_graph;
use crate::features::FeatureSnapshot;
use crate::runtime::agent_call::CallRecords;

mod context_changes;
mod work_recovery;
pub(crate) use work_recovery::{
    pending_decision, reconcile_work_child, retire_parked_work_child, CarriedLeaves, WorkCallSettlement,
};

const MAX_RUN_INPUT_BYTES: usize = 1024 * 1024;
const MAX_RUN_STATE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct GraphRunRequest {
    pub context: super::model::GraphContextState,
    pub run_id: Option<String>,
    pub session_id: String,
    pub topic_id: Option<miumiu_core::TopicId>,
    pub parent_run_id: Option<String>,
    pub graph: GraphDefinition,
    pub inputs: Value,
}

impl GraphRunRequest {
    pub fn new(session_id: impl Into<String>, graph: GraphDefinition, inputs: Value) -> Self {
        Self {
            context: super::model::GraphContextState {
                goal: graph.graph_id.clone(),
                ..Default::default()
            },
            run_id: None,
            session_id: session_id.into(),
            topic_id: None,
            parent_run_id: None,
            graph,
            inputs,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphRecoveryReport {
    pub resumed: usize,
    pub effect_unknown: usize,
    pub resumable_run_ids: Vec<String>,
    pub recovered_run_ids: Vec<String>,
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

struct RunHandles {
    drive: Arc<Mutex<()>>,
    run: Arc<Mutex<()>>,
    cancel: CancellationToken,
}

impl Default for RunHandles {
    fn default() -> Self {
        Self {
            drive: Arc::new(Mutex::new(())),
            run: Arc::new(Mutex::new(())),
            cancel: CancellationToken::new(),
        }
    }
}

#[derive(Clone)]
pub struct GraphEngine {
    work: Option<(
        super::model::WorkGraphOwner,
        crate::runtime::execution::ExecutionHandle,
    )>,
    store: GraphStore,
    executor: Arc<dyn GraphNodeExecutor>,
    handles: Arc<StdMutex<HashMap<String, RunHandles>>>,
    active_drivers: Arc<AtomicUsize>,
    drivers_idle: Arc<Notify>,
    planner: Option<Arc<dyn GraphPlanner>>,
    feature_snapshot: Arc<RwLock<FeatureSnapshot>>,
    context: Option<Arc<crate::runtime::context::ContextCoordinator>>,
}

impl GraphEngine {
    pub fn new(store: GraphStore, executor: Arc<dyn GraphNodeExecutor>) -> Self {
        Self {
            work: None,
            store,
            executor,
            handles: Arc::new(StdMutex::new(HashMap::new())),
            active_drivers: Arc::new(AtomicUsize::new(0)),
            drivers_idle: Arc::new(Notify::new()),
            planner: None,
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

    pub fn store(&self) -> &GraphStore {
        &self.store
    }

    /// Whether this engine may drive `run`: one no Work owns, or the Work
    /// graph this engine's owner and live lease are for, whichever round
    /// attempt drove it before.
    fn check_owner(&self, run: &GraphRun) -> anyhow::Result<()> {
        match (&self.work, &run.work_owner) {
            (None, None) => Ok(()),
            (Some((owner, lease)), Some(found)) if owner.same_graph(found) => lease.validate_run(lease.run()),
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

    pub async fn create_run(&self, request: GraphRunRequest) -> anyhow::Result<GraphRun> {
        let contracts = self.executor.current_tool_contracts().await?;
        self.create_run_with_contracts(request, &contracts).await
    }

    async fn create_run_with_contracts(
        &self,
        mut request: GraphRunRequest,
        contracts: &[ToolContract],
    ) -> anyhow::Result<GraphRun> {
        validate_graph(&request.graph)?;
        let encoded_inputs = serde_json::to_vec(&request.inputs)?;
        anyhow::ensure!(
            encoded_inputs.len() <= MAX_RUN_INPUT_BYTES,
            "graph run inputs are {} bytes; maximum is {MAX_RUN_INPUT_BYTES}",
            encoded_inputs.len()
        );
        anyhow::ensure!(
            !request.session_id.trim().is_empty(),
            "graph run session_id must not be empty"
        );

        let run_id = request
            .run_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let parent_cancellation = if let Some(parent_id) = request.parent_run_id.as_deref() {
            anyhow::ensure!(parent_id != run_id, "graph run cannot parent itself");
            let token = self.cancellation_token(parent_id);
            anyhow::ensure!(
                !token.is_cancelled(),
                "parent graph run '{parent_id}' is being cancelled"
            );
            self.authorize_graph_control(parent_id)?;
            let parent = self
                .store
                .get_run(parent_id)?
                .ok_or_else(|| anyhow::anyhow!("parent graph run '{parent_id}' does not exist"))?
                .value;
            anyhow::ensure!(
                matches!(
                    parent.status,
                    GraphRunStatus::Planned | GraphRunStatus::Running
                ),
                "parent graph run '{}' is not active (status {:?})",
                parent_id,
                parent.status
            );
            anyhow::ensure!(
                parent.session_id == request.session_id,
                "child graph session '{}' does not match parent session '{}'",
                request.session_id,
                parent.session_id
            );
            Some(token)
        } else {
            None
        };

        let features = self.feature_snapshot.read().await.clone();
        if request.context.goal.is_empty() {
            request.context.goal = request.graph.graph_id.clone();
        }
        let context_run =
            crate::runtime::run::RunContext::external(&request.session_id, &run_id, &features)
                .with_topic(request.topic_id);
        if self.context.is_some() && request.context.references.is_empty() {
            let selected = self.planner_context(&context_run, &request.context).await?;
            request.context.references = selected
                .records
                .into_iter()
                .map(|r| r.header.pin)
                .collect();
        }
        self.validate_references(&context_run, request.context.references.clone())
            .await?;

        let now = now_u64();
        let plan = PlanRevision {
            context_refs: request.context.references.clone(),
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.clone(),
            revision: 1,
            parent_revision: None,
            reason: PlanRevisionReason::Initial,
            content_hash: stable_hash(&serde_json::to_value(&request.graph)?)?,
            graph: request.graph.clone(),
            created_at_ts: now,
        };
        let run = GraphRun {
            work_owner: self.work.as_ref().map(|(owner, _)| owner.clone()),
            context: request.context,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.clone(),
            session_id: request.session_id,
            topic_id: request.topic_id,
            profile_id: features.profile_id,
            profile_revision: features.profile_revision,
            feature_digest: features.digest,
            tool_snapshot_digest: tool_snapshot_digest(contracts),
            parent_run_id: request.parent_run_id,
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
            payload: json!({ "graphId": request.graph.graph_id }),
            created_at_ts: now,
        };
        self.check_owner(&run)?;
        let stored = if let Some((_, lease)) = &self.work {
            lease.create_child(&self.store, run, plan, event)?
        } else {
            self.store.create_run(run, plan, event)?
        };
        self.replace_cancellation_token(&run_id);
        if parent_cancellation.is_some_and(|t| t.is_cancelled()) {
            let _ = Box::pin(self.cancel(&run_id)).await;
            anyhow::bail!("parent graph was cancelled while child '{run_id}' was being created");
        }
        Ok(stored.value)
    }

    fn spawn_driver<F>(&self, task: F) -> Pin<Box<dyn Future<Output = anyhow::Result<GraphRun>> + Send + 'static>>
    where
        F: Future<Output = anyhow::Result<GraphRun>> + Send + 'static,
    {
        let activity = self.driver_activity();
        let driver = tokio::spawn(async move {
            let _activity = activity;
            task.await
        });
        Box::pin(async move {
            driver
                .await
                .map_err(|e| anyhow::anyhow!("graph driver task failed: {e}"))?
        })
    }

    pub fn run(
        &self,
        request: GraphRunRequest,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<GraphRun>> + Send + 'static>> {
        let engine = self.clone();
        self.spawn_driver(async move {
            let run = engine.create_run(request).await?;
            engine.drive_to_completion(&run.run_id).await
        })
    }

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
        let (request, contracts) = self
            .prepare_planned_run(lease.run().clone(), goal, json!({}), references)
            .await?;
        self.create_run_with_contracts(request, &contracts).await
    }

    async fn prepare_planned_run(
        &self,
        run: crate::runtime::run::RunContext,
        goal: String,
        inputs: Value,
        references: Vec<mmdb::context::RecordPin>,
    ) -> anyhow::Result<(GraphRunRequest, Vec<ToolContract>)> {
        let planner = self
            .planner
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("dynamic graph planner is not configured"))?;
        let contracts = self.executor.current_tool_contracts().await?;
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
                available_tools: contracts.clone(),
            })
            .await?;
        let mut request = GraphRunRequest::new(run.session_id, graph, inputs);
        request.topic_id = run.topic_id;
        request.run_id = Some(run.run_id);
        request.context = state;
        Ok((request, contracts))
    }

    pub fn run_to_completion(
        &self,
        run_id: &str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<GraphRun>> + Send + 'static>> {
        let engine = self.clone();
        let run_id = run_id.to_string();
        self.spawn_driver(async move { engine.drive_to_completion(&run_id).await })
    }

    pub(crate) async fn drive_work(&self, id: &str) -> anyhow::Result<GraphRun> {
        anyhow::ensure!(self.work.is_some(), "work lease required");
        self.drive_to_completion(id).await
    }

    async fn drive_to_completion(&self, run_id: &str) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let drive_lock = self.drive_lock(run_id);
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
                if current.status.is_terminal() {
                    self.release_run_handles(run_id);
                }
                return Ok(current);
            }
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
        if !matches!(current.status, GraphRunStatus::Planned | GraphRunStatus::Running)
            || current.running_node_id.is_some()
        {
            return Ok(None);
        }
        let active_feature_digest = self.feature_snapshot.read().await.digest.clone();
        let check = if current.feature_digest != active_feature_digest {
            Some((
                GraphSuspensionReason::FeatureUnavailable,
                json!({"code": "incompatible_feature_snapshot", "expected": current.feature_digest, "actual": active_feature_digest}),
                "incompatible_feature_snapshot",
            ))
        } else {
            let actual_tool_digest = tool_snapshot_digest(&self.executor.current_tool_contracts().await?);
            (current.tool_snapshot_digest != actual_tool_digest).then(|| {
                (
                    GraphSuspensionReason::IncompatibleTool,
                    json!({"code": "incompatible_tool_snapshot", "expectedDigest": current.tool_snapshot_digest, "actualDigest": actual_tool_digest, "recoverable": !current.tool_snapshot_digest.is_empty()}),
                    "incompatible_tool_snapshot",
                )
            })
        };
        let Some((reason, payload, event_reason)) = check else {
            return Ok(None);
        };
        let run_lock = self.run_lock(&current.run_id);
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(&current.run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {}", current.run_id))?;
        if !matches!(stored.value.status, GraphRunStatus::Planned | GraphRunStatus::Running)
            || stored.value.running_node_id.is_some()
        {
            return Ok(Some(stored.value));
        }
        let node_id = stored
            .value
            .ready_node_ids
            .first()
            .cloned()
            .unwrap_or_else(|| "<run>".to_string());
        let run = self.suspend_run(
            stored,
            None,
            None,
            reason,
            node_id,
            None,
            payload,
            vec![EventSpec::run(RunEventKind::RunSuspended, json!({"reason": event_reason}))],
        )?;
        Ok(Some(run))
    }

    #[allow(clippy::too_many_arguments)]
    fn suspend_run(
        &self,
        stored: Stored<GraphRun>,
        node: Option<Stored<NodeExecution>>,
        effect: Option<CasWrite<EffectReceipt>>,
        reason: GraphSuspensionReason,
        node_id: String,
        running_node_id: Option<String>,
        payload: Value,
        specs: Vec<EventSpec>,
    ) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        run.status = GraphRunStatus::Suspended;
        run.running_node_id = running_node_id;
        run.suspension = Some(GraphSuspension {
            reason,
            node_id,
            execution_id: node.as_ref().map(|n| n.value.execution_id.clone()),
            payload,
        });
        run.updated_at_ts = now_u64();
        let events = append_events(&mut run, specs)?;
        if let Some(node) = node {
            let mut exec = node.value;
            exec.status = NodeExecutionStatus::Suspended;
            Ok(self
                .store
                .commit_checkpoint(CasWrite::update(run, stored.revision), CasWrite::update(exec, node.revision), effect, events)?
                .value)
        } else {
            Ok(self
                .store
                .commit_run_events(CasWrite::update(run, stored.revision), events)?
                .value)
        }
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
                    if let Some(changed) = self.consider_evidence(&snapshot.value, &execution_id).await? {
                        return Ok(changed);
                    }
                }
            }
        }
        let run_lock = self.run_lock(run_id);
        let attempt = {
            let _guard = run_lock.lock().await;
            self.start_next_attempt(run_id)?
        };
        let (attempt, result) = match attempt {
            None => {
                return self
                    .store
                    .get_run(run_id)?
                    .map(|s| s.value)
                    .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"));
            }
            Some(AttemptOutcome::PreflightFailed { node_kind, result }) => {
                return self.post_step(result, &node_kind, None).await;
            }
            Some(AttemptOutcome::Started(attempt)) => {
                let delay = retry_backoff(&attempt.node.retry_policy, attempt.execution.attempt);
                let dispatch = if delay.is_zero() {
                    self.dispatch(&attempt).await
                } else {
                    let cancellation = self.cancellation_token(run_id);
                    tokio::select! {
                        _ = cancellation.cancelled() => DispatchResult::Failed(cancelled_failure(attempt.node.effect_class)),
                        _ = tokio::time::sleep(delay) => self.dispatch(&attempt).await,
                    }
                };
                let _guard = run_lock.lock().await;
                let current = self
                    .store
                    .get_run(run_id)?
                    .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
                if current.value.running_node_id.as_deref() != Some(attempt.node.node_id.as_str())
                    || !matches!(current.value.status, GraphRunStatus::Running | GraphRunStatus::Planned)
                {
                    return Ok(current.value);
                }
                let result = match dispatch {
                    DispatchResult::Completed(output) => {
                        self.finish_success(current, &attempt, output, None, false)?
                    }
                    DispatchResult::Failed(failure) => {
                        let out = self.finish_failure(current, &attempt, failure.clone())?;
                        drop(_guard);
                        return self.post_step(out, &attempt.node.kind, Some(&failure)).await;
                    }
                    DispatchResult::ApprovalRequired(prompt) => {
                        let node = self
                            .store
                            .get_node_execution(&current.value.run_id, &attempt.execution.execution_id)?
                            .ok_or_else(|| anyhow::anyhow!("approval node execution is missing"))?;
                        let node_id = node.value.node_id.clone();
                        let exec_id = node.value.execution_id.clone();
                        self.suspend_run(
                            current,
                            Some(node),
                            None,
                            GraphSuspensionReason::Approval,
                            node_id.clone(),
                            Some(node_id),
                            json!({"prompt": prompt}),
                            vec![
                                EventSpec::node(RunEventKind::NodeSuspended, &exec_id, json!({"reason": "approval", "prompt": prompt})),
                                EventSpec::node(RunEventKind::RunSuspended, &exec_id, json!({"reason": "approval"})),
                            ],
                        )?
                    }
                };
                (attempt, result)
            }
        };
        self.post_step(result, &attempt.node.kind, None).await
    }

    async fn post_step(
        &self,
        result: GraphRun,
        node_kind: &NodeKind,
        failure: Option<&NodeExecutionFailure>,
    ) -> anyhow::Result<GraphRun> {
        if result.status == GraphRunStatus::Failed {
            if let Some(failure) = failure {
                match self.try_replan(&result.run_id, failure).await {
                    Ok(Some(replanned)) => return Ok(replanned),
                    Ok(None) => {}
                    Err(error) => tracing::warn!(run_id = %result.run_id, "graph replanning was not activated: {error}"),
                }
            }
        }
        if matches!(result.status, GraphRunStatus::Running | GraphRunStatus::Completed)
            && failure.is_none()
            && matches!(
                node_kind,
                NodeKind::Tool { .. } | NodeKind::RestrictedAgent { .. } | NodeKind::Agent { .. }
            )
        {
            let executions = self.store.list_node_executions(&result.run_id)?;
            if let Some(exec_id) = result.context.pending_evidence.as_deref().or_else(|| {
                executions
                    .iter()
                    .rev()
                    .find(|e| e.value.plan_revision == result.active_plan_revision && e.value.status == NodeExecutionStatus::Succeeded)
                    .map(|e| e.value.execution_id.as_str())
            }) {
                if let Some(replanned) = self.consider_evidence(&result, exec_id).await? {
                    return Ok(replanned);
                }
            }
        }
        Ok(result)
    }

    fn direct_live_children(&self, parent_run_id: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .store
            .list_runs(usize::MAX)?
            .into_iter()
            .filter(|r| {
                r.value.parent_run_id.as_deref() == Some(parent_run_id)
                    && !r.value.status.is_terminal()
            })
            .map(|r| r.value.run_id)
            .collect())
    }

    async fn cancel_children(&self, parent_run_id: &str) {
        if let Ok(children) = self.direct_live_children(parent_run_id) {
            for child_id in children {
                if let Err(error) = Box::pin(self.cancel(&child_id)).await {
                    tracing::warn!(parent_run_id, child_run_id = %child_id, "failed to cancel child graph: {error}");
                }
            }
        }
    }

    pub async fn cancel(&self, run_id: &str) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        self.cancellation_token(run_id).cancel();
        self.cancel_children(run_id).await;
        let run_lock = self.run_lock(run_id);
        let guard = run_lock.lock().await;
        self.cancellation_token(run_id).cancel();
        self.cancel_children(run_id).await;

        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        let failed_can_replan = stored.value.status == GraphRunStatus::Failed
            && self.failed_run_has_replan_budget(&stored.value)?;
        let result = if stored.value.status.is_terminal() && !failed_can_replan {
            stored.value
        } else if let Some(node_id) = stored.value.running_node_id.clone() {
            if let Some(node) = self.latest_running_execution(run_id, &node_id)? {
                self.cancel_running_node(stored, node)?
            } else {
                self.commit_simple_cancel(stored)?
            }
        } else if let Some((execution, receipt)) = self.unresolved_effect_execution(run_id)? {
            let effect_key = execution.value.effect_key.clone();
            self.commit_effect_unknown(
                stored,
                execution,
                Some(receipt),
                "cancelled_unresolved_effect",
                "cancelled while a previously prepared write effect remained unresolved",
                json!({"reason": "cancelledWithUnresolvedPreparedEffect"}),
                json!({"effectKey": effect_key}),
                true,
            )?
        } else {
            self.commit_simple_cancel(stored)?
        };
        drop(guard);
        self.release_run_handles(run_id);
        Ok(result)
    }

    fn commit_simple_cancel(&self, stored: Stored<GraphRun>) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        run.status = GraphRunStatus::Cancelled;
        run.running_node_id = None;
        run.suspension = None;
        run.error = Some("cancelled by user".to_string());
        run.updated_at_ts = now_u64();
        run.completed_at_ts = Some(run.updated_at_ts);
        let events = append_events(&mut run, vec![EventSpec::run(RunEventKind::RunCancelled, json!({"reason": "user"}))])?;
        Ok(self.store.commit_run_events(CasWrite::update(run, stored.revision), events)?.value)
    }

    pub async fn suspend(&self, run_id: &str, reason: Value) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id);
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        anyhow::ensure!(
            stored.value.running_node_id.is_none(),
            "cannot manually suspend a graph while a node is executing"
        );
        anyhow::ensure!(
            matches!(stored.value.status, GraphRunStatus::Planned | GraphRunStatus::Running),
            "graph run is not active"
        );
        let node_id = stored
            .value
            .ready_node_ids
            .first()
            .cloned()
            .unwrap_or_else(|| "<run>".to_string());
        self.suspend_run(
            stored,
            None,
            None,
            GraphSuspensionReason::Manual,
            node_id,
            None,
            reason,
            vec![EventSpec::run(RunEventKind::RunSuspended, json!({"reason": "manual"}))],
        )
    }

    fn ensure_parent_live(&self, run: &GraphRun) -> anyhow::Result<()> {
        let Some(parent_id) = run.parent_run_id.as_deref() else {
            return Ok(());
        };
        let parent = self
            .store
            .get_run(parent_id)?
            .ok_or_else(|| anyhow::anyhow!("parent graph run '{parent_id}' does not exist"))?;
        anyhow::ensure!(
            matches!(
                parent.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::EffectUnknown
            ),
            "cannot operate on child graph '{}' while parent '{}' has status {:?}",
            run.run_id,
            parent.value.run_id,
            parent.value.status
        );
        Ok(())
    }

    pub async fn resume(&self, run_id: &str) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id);
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        anyhow::ensure!(stored.value.status == GraphRunStatus::Suspended, "graph run is not suspended");
        self.ensure_parent_live(&stored.value)?;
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
                if suspension.reason == GraphSuspensionReason::Approval { "approval" } else { "effect" }
            );
        }
        match suspension.reason {
            GraphSuspensionReason::FeatureUnavailable => {
                anyhow::ensure!(
                    stored.value.feature_digest == self.feature_snapshot.read().await.digest,
                    "cannot resume graph run: feature snapshot mismatch remains"
                );
            }
            GraphSuspensionReason::IncompatibleTool => {
                let actual = tool_snapshot_digest(&self.executor.current_tool_contracts().await?);
                anyhow::ensure!(
                    !stored.value.tool_snapshot_digest.is_empty() && stored.value.tool_snapshot_digest == actual,
                    "cannot resume graph run: tool snapshot mismatch remains"
                );
            }
            GraphSuspensionReason::Approval | GraphSuspensionReason::EffectUnknown | GraphSuspensionReason::Manual => {}
        }

        let result = if let Some(node_id) = stored.value.running_node_id.clone() {
            let node = self
                .suspension_execution(run_id, &suspension, NodeExecutionStatus::Suspended)?
                .ok_or_else(|| anyhow::anyhow!("suspended node execution is missing"))?;
            anyhow::ensure!(node.value.node_id == node_id, "suspension execution does not match running node");
            let mut run = stored.value;
            run.status = GraphRunStatus::Running;
            run.running_node_id = None;
            run.suspension = None;
            run.error = None;
            run.updated_at_ts = now_u64();
            let mut execution = node.value;
            push_ready(&mut run.ready_node_ids, execution.node_id.clone());
            execution.status = NodeExecutionStatus::Interrupted;
            execution.completed_at_ts = Some(run.updated_at_ts);
            execution.error_code = Some("resumed".to_string());
            execution.error = Some("previous suspended attempt was superseded".to_string());
            let events = append_events(
                &mut run,
                vec![EventSpec::node(RunEventKind::RunResumed, &execution.execution_id, json!({"nodeId": execution.node_id}))],
            )?;
            self.store
                .commit_checkpoint(CasWrite::update(run, stored.revision), CasWrite::update(execution, node.revision), None, events)?
                .value
        } else {
            let mut run = stored.value;
            run.status = GraphRunStatus::Running;
            run.suspension = None;
            run.error = None;
            run.updated_at_ts = now_u64();
            let events = append_events(&mut run, vec![EventSpec::run(RunEventKind::RunResumed, json!({}))])?;
            self.store.commit_run_events(CasWrite::update(run, stored.revision), events)?.value
        };
        self.replace_cancellation_token(run_id);
        Ok(result)
    }

    pub async fn resolve_approval(
        &self,
        run_id: &str,
        approved: bool,
        payload: Value,
    ) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id);
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        self.ensure_parent_live(&stored.value)?;
        let suspension = stored
            .value
            .suspension
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("graph run is not awaiting approval"))?;
        anyhow::ensure!(
            stored.value.status == GraphRunStatus::Suspended && suspension.reason == GraphSuspensionReason::Approval,
            "graph run is not awaiting approval"
        );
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
            prior_effect_uncertain: false,
        };
        let output = NodeExecutionOutput {
            context_sources: Vec::new(),
            output: json!({ "approved": approved, "payload": payload }),
            external_receipt_id: None,
        };
        let mut result = self.finish_success(stored, &attempt, output, Some(approved), false)?;
        self.replace_cancellation_token(run_id);
        result.suspension = None;
        Ok(result)
    }

    pub async fn resolve_effect(
        &self,
        run_id: &str,
        resolution: EffectResolution,
    ) -> anyhow::Result<GraphRun> {
        self.authorize_graph_control(run_id)?;
        let run_lock = self.run_lock(run_id);
        let _guard = run_lock.lock().await;
        let stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        self.ensure_parent_live(&stored.value)?;
        let suspension = stored
            .value
            .suspension
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("graph run has no unresolved effect"))?;
        anyhow::ensure!(
            stored.value.status == GraphRunStatus::EffectUnknown
                && suspension.reason == GraphSuspensionReason::EffectUnknown,
            "graph run has no unresolved effect"
        );
        let node_id = suspension.node_id.clone();
        let execution = self
            .suspension_execution(run_id, suspension, NodeExecutionStatus::EffectUnknown)?
            .ok_or_else(|| anyhow::anyhow!("unknown-effect node execution is missing"))?;
        anyhow::ensure!(
            execution.value.status == NodeExecutionStatus::EffectUnknown,
            "latest node execution is not effect-unknown"
        );
        let plan = self.active_plan(&stored.value)?;
        let node = graph_node(&plan.value.graph, &node_id)?.clone();

        let result = match resolution {
            EffectResolution::Committed { output, external_receipt_id } => {
                self.validate_resolved_effect_output(&stored.value.tool_snapshot_digest, &node, &output)
                    .await?;
                if external_receipt_id.as_deref().is_some_and(|r| r.is_empty() || r.len() > 4_096) {
                    anyhow::bail!("external effect receipt id must be 1..=4096 bytes");
                }
                let attempt = StartedAttempt {
                    run: stored.value.clone(),
                    node,
                    execution: execution.value,
                    idempotency_key: None,
                    prior_effect_uncertain: true,
                };
                self.finish_success(
                    stored,
                    &attempt,
                    NodeExecutionOutput { context_sources: Vec::new(), output, external_receipt_id },
                    None,
                    true,
                )?
            }
            EffectResolution::NotCommitted { retry } => {
                let mut run = stored.value;
                let mut node_execution = execution.value;
                node_execution.status = if retry { NodeExecutionStatus::Interrupted } else { NodeExecutionStatus::Failed };
                node_execution.error_code = Some("effect_resolved_not_committed".to_string());
                node_execution.error = Some("operator confirmed the external effect did not commit".to_string());
                let effect = match node_execution.effect_key.as_deref() {
                    Some(key) => self.store.get_effect(run_id, key)?,
                    None => None,
                }
                .map(|s| {
                    let mut receipt = s.value;
                    receipt.status = EffectReceiptStatus::NotCommitted;
                    CasWrite::update(receipt, s.revision)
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
                    push_ready(&mut run.ready_node_ids, node_execution.node_id.clone());
                    specs.push(EventSpec::node(RunEventKind::NodeReady, &node_execution.execution_id, json!({"nodeId": node_execution.node_id, "operatorResolved": true})));
                    specs.push(EventSpec::node(RunEventKind::RunResumed, &node_execution.execution_id, json!({"reason": "effectNotCommitted"})));
                } else {
                    run.status = GraphRunStatus::Failed;
                    run.error = node_execution.error.clone();
                    run.completed_at_ts = Some(run.updated_at_ts);
                    specs.push(EventSpec::node(RunEventKind::RunFailed, &node_execution.execution_id, json!({"reason": "effectNotCommitted"})));
                }
                let events = append_events(&mut run, specs)?;
                self.store
                    .commit_checkpoint(CasWrite::update(run, stored.revision), CasWrite::update(node_execution, execution.revision), effect, events)?
                    .value
            }
        };
        self.replace_cancellation_token(run_id);
        Ok(result)
    }

    /// Startup recovery of the runs the last process left mid-flight. A
    /// running node that cannot have changed anything runs again; a
    /// running write is in doubt, unless the stores tell what became of
    /// the effect it started through the harness (`calls`, the second
    /// pass of H-line §4.7, `recovered_end`): then it ends as its executor
    /// would have returned it.
    pub async fn recover_incomplete(&self, calls: &CallRecords<'_>) -> anyhow::Result<GraphRecoveryReport> {
        let mut report = GraphRecoveryReport::default();
        let mut statuses = HashMap::new();
        for stored in self.store.list_runs(usize::MAX)? {
            statuses.insert(stored.value.run_id.clone(), stored.value.status);
            if !matches!(
                stored.value.status,
                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning
            ) {
                continue;
            }
            if stored.value.work_owner.is_none() {
                report.recovered_run_ids.push(stored.value.run_id.clone());
            }
            if stored.value.status == GraphRunStatus::Replanning
                && stored.value.context.pending_evidence.is_some()
                && stored.value.context.pending_change.is_none()
            {
                // An interrupted evidence check changed nothing yet: the run goes back to
                // Running and the driver asks again.
                let mut run = stored.value;
                run.status = GraphRunStatus::Running;
                run.updated_at_ts = now_u64();
                let run_id = run.run_id.clone();
                let events = append_events(
                    &mut run,
                    vec![EventSpec::run(
                        RunEventKind::ReplanDiscarded,
                        json!({"reason": "evidence check interrupted by process restart"}),
                    )],
                )?;
                self.store.commit_run_events(CasWrite::update(run, stored.revision), events)?;
                statuses.insert(run_id.clone(), GraphRunStatus::Running);
                report.resumable_run_ids.push(run_id);
                continue;
            }
            if stored.value.status == GraphRunStatus::Replanning {
                self.fail_inconsistent_recovery(stored, "replanning was interrupted by process restart")?;
                statuses.insert(
                    report.recovered_run_ids.last().cloned().unwrap_or_default(),
                    GraphRunStatus::Failed,
                );
                continue;
            }
            self.replace_cancellation_token(&stored.value.run_id);
            let run_id = stored.value.run_id.clone();
            let Some(node_id) = stored.value.running_node_id.clone() else {
                report.resumable_run_ids.push(run_id);
                continue;
            };
            let Some(execution) = self.latest_running_execution(&run_id, &node_id)? else {
                self.fail_inconsistent_recovery(stored, "running graph node has no durable running execution")?;
                statuses.insert(run_id, GraphRunStatus::Failed);
                continue;
            };
            if execution.value.effect_class == EffectClass::NonIdempotentWrite
                || (stored.value.work_owner.is_some()
                    && execution.value.effect_class == EffectClass::IdempotentWrite)
            {
                let end = self.recovered_end(&stored.value, &execution.value, calls).unwrap_or_else(|error| {
                    tracing::warn!(%run_id, execution_id = %execution.value.execution_id, %error, "a restart cannot tell what a running write did");
                    None
                });
                let recovered = match end {
                    Some(end) => self.finish_recovered(stored, execution, end)?,
                    None => self.mark_recovery_effect_unknown(stored, execution)?,
                };
                match recovered.status {
                    GraphRunStatus::EffectUnknown => report.effect_unknown += 1,
                    GraphRunStatus::Planned | GraphRunStatus::Running => report.resumable_run_ids.push(run_id.clone()),
                    _ => {}
                }
                statuses.insert(run_id, recovered.status);
            } else {
                self.requeue_interrupted(stored, execution)?;
                statuses.insert(run_id.clone(), GraphRunStatus::Running);
                report.resumable_run_ids.push(run_id);
            }
        }

        let mut final_resumable = Vec::with_capacity(report.resumable_run_ids.len());
        for run_id in std::mem::take(&mut report.resumable_run_ids) {
            let Some(stored) = self.store.get_run(&run_id)? else { continue };
            if stored.value.work_owner.is_some()
                || !matches!(stored.value.status, GraphRunStatus::Planned | GraphRunStatus::Running)
            {
                continue;
            }
            let orphan = stored.value.parent_run_id.as_deref().is_some_and(|pid| {
                !matches!(
                    statuses.get(pid).copied(),
                    Some(GraphRunStatus::Planned | GraphRunStatus::Running)
                )
            });
            if orphan {
                let _ = self.cancel(&run_id).await;
                continue;
            }
            final_resumable.push(run_id);
        }
        report.resumable_run_ids = final_resumable;
        report.resumed = report.resumable_run_ids.len();
        Ok(report)
    }

    async fn try_replan(
        &self,
        run_id: &str,
        failure: &NodeExecutionFailure,
    ) -> anyhow::Result<Option<GraphRun>> {
        if failure.effect_unknown || failure.code == "cancelled" {
            return Ok(None);
        }
        let Some(snapshot) = self.store.get_run(run_id)? else { return Ok(None) };
        if snapshot.value.status != GraphRunStatus::Failed {
            return Ok(None);
        }
        let failed = self
            .store
            .list_node_executions(run_id)?
            .into_iter()
            .filter(|e| {
                e.value.plan_revision == snapshot.value.active_plan_revision
                    && e.value.status == NodeExecutionStatus::Failed
            })
            .max_by_key(|e| e.value.completed_at_ts)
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

    fn failed_run_has_replan_budget(&self, run: &GraphRun) -> anyhow::Result<bool> {
        if self.planner.is_none() {
            return Ok(false);
        }
        Ok(run.replan_count < self.active_plan(run)?.value.graph.limits.max_replans)
    }

    fn start_next_attempt(&self, run_id: &str) -> anyhow::Result<Option<AttemptOutcome>> {
        let mut stored = self
            .store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
        if !matches!(stored.value.status, GraphRunStatus::Planned | GraphRunStatus::Running)
            || stored.value.context.pending_change.is_some()
            || stored.value.context.pending_evidence.is_some()
        {
            return Ok(None);
        }
        anyhow::ensure!(stored.value.running_node_id.is_none(), "graph run already has a running node");

        if stored.value.status == GraphRunStatus::Planned {
            let mut run = stored.value;
            run.status = GraphRunStatus::Running;
            run.updated_at_ts = now_u64();
            let events = append_events(&mut run, vec![EventSpec::run(RunEventKind::PlanActivated, json!({}))])?;
            stored = self.store.commit_run_events(CasWrite::update(run, stored.revision), events)?;
        }
        if stored.value.ready_node_ids.is_empty() {
            let mut run = stored.value;
            run.status = GraphRunStatus::Failed;
            run.error = Some("graph has no ready node and no completed terminal".to_string());
            run.completed_at_ts = Some(now_u64());
            run.updated_at_ts = run.completed_at_ts.unwrap();
            let err = run.error.clone();
            let events = append_events(&mut run, vec![EventSpec::run(RunEventKind::RunFailed, json!({"error": err}))])?;
            self.store.commit_run_events(CasWrite::update(run, stored.revision), events)?;
            anyhow::bail!("graph has no ready node and no completed terminal");
        }

        let plan = self.active_plan(&stored.value)?;
        let node_id = stored.value.ready_node_ids[0].clone();
        let node = graph_node(&plan.value.graph, &node_id)?.clone();
        let executions = self.store.list_node_executions(run_id)?;
        let (mut max_attempt, mut interrupted) = (0_u32, 0_u32);
        for e in executions
            .iter()
            .filter(|e| e.value.plan_revision == stored.value.active_plan_revision && e.value.node_id == node_id)
        {
            max_attempt = max_attempt.max(e.value.attempt);
            if e.value.status == NodeExecutionStatus::Interrupted {
                interrupted += 1;
            }
        }
        let attempt_num = max_attempt.saturating_add(1);
        anyhow::ensure!(
            attempt_num <= node.retry_policy.max_attempts.max(1).saturating_add(interrupted),
            "node '{node_id}' exceeded its durable attempt limit"
        );

        let context = BindingContext {
            inputs: &stored.value.inputs,
            state: &stored.value.state,
        };
        let mut preflight_failure = None;
        let input = match build_node_input(&node, &context) {
            Ok(input) => input,
            Err(error) => {
                let code = if error.to_string().contains("would exceed maximum") {
                    "input_too_large"
                } else {
                    "binding_error"
                };
                preflight_failure = Some(NodeExecutionFailure::permanent(code, error.to_string()));
                Value::Null
            }
        };
        let input_hash = stable_hash(&input)?;
        if preflight_failure.is_none() {
            if let Err(error) = self.reject_duplicate_effect(&stored.value, &node, &input) {
                preflight_failure = Some(NodeExecutionFailure::permanent(
                    "completed_effect_replay",
                    error.to_string(),
                ));
            }
        }
        let write_effect_key = node
            .effect_class
            .is_write()
            .then(|| stable_effect_key(run_id, stored.value.active_plan_revision, &node_id));
        let idempotency_key = match node.idempotency_key.as_ref() {
            None => write_effect_key.clone(),
            Some(binding) => match resolve_value(binding, &context).map(value_to_idempotency_key) {
                Ok(Ok(biz)) => Some(write_effect_key.as_ref().map_or(biz.clone(), |ek| scoped_idempotency_key(ek, &biz))),
                Ok(Err(error)) => {
                    preflight_failure = Some(NodeExecutionFailure::permanent("invalid_idempotency_key", error.to_string()));
                    None
                }
                Err(error) => {
                    preflight_failure = Some(NodeExecutionFailure::permanent("idempotency_binding_error", error.to_string()));
                    None
                }
            },
        };

        let now = now_u64();
        let execution_id = execution_id(run_id, stored.value.active_plan_revision, &node_id, attempt_num);
        let execution = NodeExecution {
            schema_version: GRAPH_SCHEMA_VERSION,
            execution_id: execution_id.clone(),
            run_id: run_id.to_string(),
            plan_revision: stored.value.active_plan_revision,
            node_id: node_id.clone(),
            attempt: attempt_num,
            status: NodeExecutionStatus::Running,
            effect_class: node.effect_class,
            effect_key: write_effect_key.clone(),
            input,
            output: None,
            input_hash: input_hash.clone(),
            output_hash: None,
            started_at_ts: now,
            completed_at_ts: None,
            error_code: None,
            error: None,
            child: None,
        };
        let mut prior_effect_uncertain = false;
        let effect = if let Some(effect_key) = write_effect_key {
            let existing = self.store.get_effect(run_id, &effect_key)?;
            prior_effect_uncertain = existing.as_ref().is_some_and(|s| {
                matches!(s.value.status, EffectReceiptStatus::Prepared | EffectReceiptStatus::Unknown)
            });
            let resolved_key = idempotency_key.clone().unwrap_or_default();
            let identity_changed = existing.as_ref().is_some_and(|s| {
                s.value.request_hash != input_hash || s.value.idempotency_key != resolved_key
            });
            if identity_changed {
                preflight_failure = Some(NodeExecutionFailure::effect_unknown(
                    "idempotency_identity_changed",
                    "durable effect receipt does not match the retried request or idempotency key",
                ));
            } else if existing.as_ref().is_some_and(|s| {
                matches!(
                    s.value.status,
                    EffectReceiptStatus::Committed
                        | EffectReceiptStatus::Unknown
                        | EffectReceiptStatus::PartiallyCommitted
                )
            }) {
                preflight_failure = Some(NodeExecutionFailure::effect_unknown(
                    "effect_receipt_already_resolved",
                    "durable effect receipt is already committed or unresolved",
                ));
            }
            let cas = match existing {
                Some(s) if identity_changed => CasWrite::update(s.value, s.revision),
                Some(s) => {
                    let mut receipt = s.value;
                    if preflight_failure.is_none() && receipt.status == EffectReceiptStatus::NotCommitted {
                        receipt.status = EffectReceiptStatus::Prepared;
                        receipt.external_receipt_id = None;
                        receipt.result_hash = None;
                        receipt.committed_at_ts = None;
                    }
                    CasWrite::update(receipt, s.revision)
                }
                None => CasWrite::create(EffectReceipt {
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
                    idempotency_key: resolved_key,
                    external_receipt_id: None,
                    result_hash: None,
                    prepared_at_ts: now,
                    committed_at_ts: None,
                }),
            };
            Some(cas)
        } else {
            None
        };
        // An agent node that dispatches makes one agent call, which both
        // executors key by the execution's id under its graph run: the
        // record names the call before it starts.
        let mut execution = execution;
        if preflight_failure.is_none() && matches!(node.kind, NodeKind::Agent { .. }) {
            execution.child = Some(miumiu_contracts::harness::ChildCall::of(run_id, &execution_id));
        }

        let mut run = stored.value;
        if let Some((owner, _)) = &self.work {
            // The round attempt that starts the node is the one it runs
            // under: the record names it with the node.
            run.work_owner = Some(owner.clone());
        }
        run.ready_node_ids.remove(0);
        run.running_node_id = Some(node_id);
        run.status = GraphRunStatus::Running;
        run.suspension = None;
        run.error = None;
        run.updated_at_ts = now;
        let mut specs = Vec::new();
        if preflight_failure.is_none()
            && effect.as_ref().is_some_and(|e| e.value.status == EffectReceiptStatus::Prepared)
        {
            specs.push(EventSpec::node(
                RunEventKind::EffectPrepared,
                &execution_id,
                json!({"effectKey": execution.effect_key}),
            ));
        }
        specs.push(EventSpec::node(
            RunEventKind::NodeStarted,
            &execution_id,
            json!({"nodeId": execution.node_id, "attempt": attempt_num}),
        ));
        let events = append_events(&mut run, specs)?;
        let updated = self.store.commit_checkpoint(
            CasWrite::update(run, stored.revision),
            CasWrite::create(execution.clone()),
            effect,
            events,
        )?;
        let attempt = StartedAttempt {
            run: updated.value.clone(),
            node: node.clone(),
            execution,
            idempotency_key,
            prior_effect_uncertain,
        };
        if let Some(failure) = preflight_failure {
            let failed_run = self.finish_failure(updated, &attempt, failure)?;
            return Ok(Some(AttemptOutcome::PreflightFailed {
                node_kind: node.kind,
                result: failed_run,
            }));
        }
        Ok(Some(AttemptOutcome::Started(attempt)))
    }

    async fn dispatch(&self, attempt: &StartedAttempt) -> DispatchResult {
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
                let ctx = BindingContext {
                    inputs: &attempt.run.inputs,
                    state: &attempt.run.state,
                };
                match evaluate_predicate(predicate, &ctx) {
                    Ok(matched) => DispatchResult::Completed(NodeExecutionOutput {
                        context_sources: Vec::new(),
                        output: json!({"matched": matched}),
                        external_receipt_id: None,
                    }),
                    Err(e) => DispatchResult::Failed(NodeExecutionFailure::permanent("guard_error", e.to_string())),
                }
            }
            NodeKind::Approval { prompt } => DispatchResult::ApprovalRequired(prompt.clone()),
            NodeKind::Tool { .. } | NodeKind::RestrictedAgent { .. } | NodeKind::Agent { .. } => {
                let request = NodeExecutionRequest {
                    execution_id: attempt.execution.execution_id.clone(),
                    run_id: attempt.run.run_id.clone(),
                    session_id: attempt.run.session_id.clone(),
                    topic_id: attempt.run.topic_id,
                    plan_revision: attempt.run.active_plan_revision,
                    tool_snapshot_digest: attempt.run.tool_snapshot_digest.clone(),
                    node: attempt.node.clone(),
                    input: attempt.execution.input.clone(),
                    attempt: attempt.execution.attempt,
                    idempotency_key: attempt.idempotency_key.clone(),
                };
                let cancellation = self.cancellation_token(&attempt.run.run_id);
                let lifetime = crate::runtime::blocking::Attempt {
                    stop: cancellation.child_token(),
                    ..Default::default()
                };
                let _cancel_on_drop = lifetime.stop.clone().drop_guard();
                let execute = lifetime.scope(self.executor.execute(request));
                let result = tokio::select! {
                    _ = cancellation.cancelled() => Err(cancelled_failure(attempt.node.effect_class)),
                    res = async {
                        match attempt.node.timeout_ms {
                            Some(ms) => tokio::time::timeout(Duration::from_millis(ms), execute)
                                .await
                                .unwrap_or_else(|_| Err(timeout_failure(attempt.node.effect_class))),
                            None => execute.await,
                        }
                    } => res,
                };
                lifetime.stop.cancel();
                lifetime.jobs.drain().await;
                match result {
                    Ok(output) => DispatchResult::Completed(output),
                    Err(error) => DispatchResult::Failed(error),
                }
            }
        }
    }

    pub(super) fn complete_terminal_run(
        &self,
        run: &mut GraphRun,
        specs: &mut Vec<EventSpec>,
        assess_evidence: bool,
        evidence_exec_id: Option<&str>,
        completed_payload: Value,
    ) -> anyhow::Result<()> {
        run.completed_at_ts = Some(run.updated_at_ts);
        if (assess_evidence || run.context.pending_change.is_some()) && evidence_exec_id.is_some() {
            run.context.pending_evidence = evidence_exec_id.map(str::to_string);
            run.completed_at_ts = None;
        } else {
            run.status = GraphRunStatus::Completed;
            specs.push(EventSpec::run(RunEventKind::RunCompleted, completed_payload));
        }
        Ok(())
    }

    fn finish_success(
        &self,
        stored: Stored<GraphRun>,
        attempt: &StartedAttempt,
        output: NodeExecutionOutput,
        approval: Option<bool>,
        effect_resolved: bool,
    ) -> anyhow::Result<GraphRun> {
        let encoded_len = match serde_json::to_vec(&output.output) {
            Ok(bytes) => bytes.len(),
            Err(error) => {
                return self.finish_failure(
                    stored,
                    attempt,
                    post_dispatch_failure(attempt.node.effect_class, "invalid_output", error),
                );
            }
        };
        if encoded_len > MAX_NODE_OUTPUT_BYTES {
            return self.finish_failure(
                stored,
                attempt,
                post_dispatch_failure(
                    attempt.node.effect_class,
                    "output_too_large",
                    anyhow::anyhow!("node output is {encoded_len} bytes; maximum is {MAX_NODE_OUTPUT_BYTES}"),
                ),
            );
        }
        let execution_stored = self
            .store
            .get_node_execution(&stored.value.run_id, &attempt.execution.execution_id)?
            .ok_or_else(|| anyhow::anyhow!("node execution disappeared during completion"))?;
        let plan = self.active_plan(&stored.value)?;
        let stored_revision = stored.revision;
        let original_run = stored.value;
        let mut run = original_run.clone();
        let previous_state = run.state.clone();
        let fail_staged = |code: &str, err: anyhow::Error| {
            self.finish_failure(
                Stored { value: original_run.clone(), revision: stored_revision },
                attempt,
                post_dispatch_failure(attempt.node.effect_class, code, err),
            )
        };
        if let Err(error) = record_node_output(&mut run.state, &attempt.node, &output.output) {
            return fail_staged("output_record_failed", error);
        }
        let executions = self.store.list_node_executions(&run.run_id)?;
        let mut completed = completed_node_ids(&executions, &run.state, run.active_plan_revision);
        let decisions = match record_edge_decisions(
            &plan.value.graph,
            &attempt.node.node_id,
            &run.inputs,
            &mut run.state,
            EdgeOutcome::Success { approval },
        ) {
            Ok(d) => d,
            Err(error) => return fail_staged("edge_evaluation_failed", error),
        };
        completed.insert(attempt.node.node_id.clone());
        let skipped = propagate_skips(&plan.value.graph, &mut run.state, &completed)?;
        for node_id in compute_ready(&plan.value.graph, &run.state, &completed, &run.ready_node_ids) {
            push_ready(&mut run.ready_node_ids, node_id);
        }
        if let Err(error) = ensure_run_state_bound(&run.state) {
            return fail_staged("run_state_too_large", error);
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
            specs.push(EventSpec::node(RunEventKind::EffectResolved, &execution.execution_id, json!({"committed": true})));
        }
        if effect.is_some() {
            specs.push(EventSpec::node(RunEventKind::EffectCommitted, &execution.execution_id, json!({"effectKey": execution.effect_key})));
        }
        if approval.is_some() {
            specs.push(EventSpec::node(RunEventKind::ApprovalResolved, &execution.execution_id, json!({"approved": approval})));
        }
        specs.push(EventSpec::node(
            RunEventKind::NodeSucceeded,
            &execution.execution_id,
            json!({"nodeId": execution.node_id, "outputHash": execution.output_hash, "edgeDecisions": decisions}),
        ));
        for node_id in skipped {
            specs.push(EventSpec::run(RunEventKind::NodeSkipped, json!({"nodeId": node_id})));
        }
        for node_id in &run.ready_node_ids {
            specs.push(EventSpec::run(RunEventKind::NodeReady, json!({"nodeId": node_id})));
        }

        let assess_evidence = self.failed_run_has_replan_budget(&run)?
            && matches!(
                attempt.node.kind,
                NodeKind::Tool { .. } | NodeKind::RestrictedAgent { .. } | NodeKind::Agent { .. }
            );
        if assess_evidence {
            run.context.pending_evidence = Some(execution.execution_id.clone());
        }
        if run.ready_node_ids.is_empty() {
            if completed_terminal(&plan.value.graph, &completed) {
                self.complete_terminal_run(
                    &mut run,
                    &mut specs,
                    assess_evidence,
                    Some(&execution.execution_id),
                    json!({"terminalNodeId": attempt.node.node_id}),
                )?;
            } else {
                run.status = GraphRunStatus::Failed;
                run.error = Some("graph reached a dead end before a terminal node".to_string());
                run.completed_at_ts = Some(run.updated_at_ts);
                specs.push(EventSpec::run(RunEventKind::RunFailed, json!({"error": run.error})));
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
        let now = now_u64();
        execution.completed_at_ts = Some(now);
        execution.error_code = Some(failure.code.clone());
        execution.error = Some(failure.message.clone());
        run.running_node_id = None;
        run.updated_at_ts = now;
        run.error = Some(failure.message.clone());

        let effect = match execution.effect_key.as_deref() {
            Some(key) => self.store.get_effect(&run.run_id, key)?,
            None => None,
        };
        let retry = failure.retryable
            && attempt.node.effect_class.is_retry_safe()
            && execution.attempt < attempt.node.retry_policy.max_attempts.max(1);
        let effect_unknown = failure.effect_unknown
            || (attempt.node.effect_class.is_write()
                && (failure.effect_may_have_started || attempt.prior_effect_uncertain)
                && !retry);

        if effect_unknown {
            return self.commit_effect_unknown(
                Stored { value: run, revision: stored.revision },
                Stored { value: execution, revision: execution_stored.revision },
                effect,
                &failure.code,
                &failure.message,
                json!({"code": failure.code, "message": failure.message, "effectKey": attempt.execution.effect_key}),
                json!({"effectKey": attempt.execution.effect_key}),
                false,
            );
        }

        let updated_effect = effect.map(|s| {
            let mut receipt = s.value;
            if !failure.effect_may_have_started && !attempt.prior_effect_uncertain {
                receipt.status = EffectReceiptStatus::NotCommitted;
            }
            CasWrite::update(receipt, s.revision)
        });

        let suspension_reason = match failure.code.as_str() {
            "feature_unavailable" => Some(GraphSuspensionReason::FeatureUnavailable),
            "incompatible_tool" | "incompatible_tool_snapshot" | "effect_contract_mismatch" => {
                Some(GraphSuspensionReason::IncompatibleTool)
            }
            _ => None,
        };
        if let Some(reason) = suspension_reason {
            let node_id = execution.node_id.clone();
            let exec_id = execution.execution_id.clone();
            let error_code = execution.error_code.clone();
            return self.suspend_run(
                Stored { value: run, revision: stored.revision },
                Some(Stored { value: execution, revision: execution_stored.revision }),
                updated_effect,
                reason,
                node_id.clone(),
                Some(node_id),
                json!({"code": failure.code, "message": failure.message}),
                vec![
                    EventSpec::node(RunEventKind::NodeSuspended, &exec_id, json!({"code": error_code})),
                    EventSpec::node(RunEventKind::RunSuspended, &exec_id, json!({"reason": format!("{reason:?}")})),
                ],
            );
        }

        execution.status = NodeExecutionStatus::Failed;
        let previous_state = run.state.clone();
        let mut specs = vec![EventSpec::node(
            RunEventKind::NodeFailed,
            &execution.execution_id,
            json!({"nodeId": execution.node_id, "code": execution.error_code, "error": execution.error, "retry": retry}),
        )];
        if retry {
            run.status = GraphRunStatus::Running;
            run.error = None;
            push_ready(&mut run.ready_node_ids, execution.node_id.clone());
            specs.push(EventSpec::run(RunEventKind::NodeReady, json!({"nodeId": execution.node_id, "retry": true})));
        } else {
            let decisions = record_edge_decisions(
                &plan.value.graph,
                &execution.node_id,
                &run.inputs,
                &mut run.state,
                EdgeOutcome::Failure(&failure.code),
            )?;
            if decisions.values().any(|v| v == &Value::Bool(true)) {
                let executions = self.store.list_node_executions(&run.run_id)?;
                let mut completed = completed_node_ids(&executions, &run.state, run.active_plan_revision);
                completed.insert(execution.node_id.clone());
                for node_id in propagate_skips(&plan.value.graph, &mut run.state, &completed)? {
                    specs.push(EventSpec::run(RunEventKind::NodeSkipped, json!({"nodeId": node_id})));
                }
                for node_id in compute_ready(&plan.value.graph, &run.state, &completed, &run.ready_node_ids) {
                    push_ready(&mut run.ready_node_ids, node_id.clone());
                    specs.push(EventSpec::run(RunEventKind::NodeReady, json!({"nodeId": node_id})));
                }
            } else {
                run.ready_node_ids.clear();
            }
            if run.ready_node_ids.is_empty() {
                run.status = GraphRunStatus::Failed;
                run.completed_at_ts = Some(run.updated_at_ts);
                specs.push(EventSpec::run(RunEventKind::RunFailed, json!({"error": run.error, "edgeDecisions": decisions})));
            } else {
                run.status = GraphRunStatus::Running;
                run.error = None;
            }
        }
        if run.state != previous_state {
            run.state_revision = run.state_revision.saturating_add(1);
        }
        let events = append_events(&mut run, specs)?;
        Ok(self
            .store
            .commit_checkpoint(
                CasWrite::update(run, stored.revision),
                CasWrite::update(execution, execution_stored.revision),
                updated_effect,
                events,
            )?
            .value)
    }

    fn cancel_running_node(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
    ) -> anyhow::Result<GraphRun> {
        let receipt = match node.value.effect_key.as_deref() {
            Some(key) => self.store.get_effect(&stored.value.run_id, key)?,
            None => None,
        };
        if node.value.effect_class.is_write() {
            let effect_key = node.value.effect_key.clone();
            return self.commit_effect_unknown(
                stored,
                node,
                receipt,
                "cancelled",
                "cancelled by user",
                json!({"reason": "cancelled while effect was in flight"}),
                json!({"effectKey": effect_key}),
                false,
            );
        }
        let mut run = stored.value;
        let mut execution = node.value;
        let now = now_u64();
        execution.status = NodeExecutionStatus::Interrupted;
        execution.completed_at_ts = Some(now);
        execution.error_code = Some("cancelled".to_string());
        execution.error = Some("cancelled by user".to_string());
        run.running_node_id = None;
        run.updated_at_ts = now;
        run.error = execution.error.clone();
        run.status = GraphRunStatus::Cancelled;
        run.completed_at_ts = Some(now);
        let events = append_events(&mut run, vec![EventSpec::node(RunEventKind::RunCancelled, &execution.execution_id, json!({"reason": "user"}))])?;
        Ok(self
            .store
            .commit_checkpoint(CasWrite::update(run, stored.revision), CasWrite::update(execution, node.revision), None, events)?
            .value)
    }

    fn unresolved_effect_execution(
        &self,
        run_id: &str,
    ) -> anyhow::Result<Option<(Stored<NodeExecution>, Stored<EffectReceipt>)>> {
        let mut unresolved: Vec<_> = self
            .store
            .list_effects(run_id)?
            .into_iter()
            .filter(|e| matches!(e.value.status, EffectReceiptStatus::Prepared | EffectReceiptStatus::Unknown))
            .collect();
        anyhow::ensure!(
            unresolved.len() <= 1,
            "graph run '{run_id}' has multiple unresolved effect receipts; resolve them before cancellation"
        );
        let Some(receipt) = unresolved.pop() else { return Ok(None) };
        let execution = self
            .store
            .list_node_executions(run_id)?
            .into_iter()
            .rev()
            .find(|e| {
                e.value.effect_key.as_deref() == Some(receipt.value.effect_key.as_str())
                    && e.value.effect_class.is_write()
                    && e.value.status != NodeExecutionStatus::Succeeded
            })
            .ok_or_else(|| anyhow::anyhow!("unresolved effect receipt '{}' has no reconcilable execution", receipt.value.effect_key))?;
        Ok(Some((execution, receipt)))
    }

    /// What a restart can tell of the effect the running write `execution`
    /// of `run` started through the harness, as its executor would have
    /// returned it: an agent node's by how its child call ended (none while
    /// that is in doubt); a Work graph's tool leaf as making none when the
    /// round attempt its owner records never recorded the leaf's intent,
    /// so the gate never let it through (it waited for the owner's
    /// approval, say). Anything else stays in doubt.
    fn recovered_end(
        &self,
        run: &GraphRun,
        execution: &NodeExecution,
        calls: &CallRecords<'_>,
    ) -> anyhow::Result<Option<Result<NodeExecutionOutput, NodeExecutionFailure>>> {
        if let Some(child) = &execution.child {
            let Some(called) = calls.at_restart(child)?.called() else { return Ok(None) };
            return Ok(Some(child_node_output(called).and_then(|value| bounded_output(value, execution.effect_class))));
        }
        let Some(owner) = &run.work_owner else { return Ok(None) };
        let plan = self.active_plan(run)?;
        if !matches!(graph_node(&plan.value.graph, &execution.node_id)?.kind, NodeKind::Tool { .. }) {
            return Ok(None);
        }
        let round = &owner.round.attempt;
        if calls.ledger.attempt(round)?.is_none() || calls.ledger.action_intended(round, &leaf_action(&execution.execution_id))? {
            return Ok(None);
        }
        Ok(Some(Err(NodeExecutionFailure::permanent(
            "leaf_not_admitted",
            "the process restarted before the step passed its round's gate, so it made no effect",
        ))))
    }

    /// Ends the running `node` of `stored` with `end`, as a dispatch that
    /// returned it would have. A restart does not know whether an earlier
    /// attempt of the node left its effect in doubt, so a node tried
    /// before counts as though one did.
    fn finish_recovered(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
        end: Result<NodeExecutionOutput, NodeExecutionFailure>,
    ) -> anyhow::Result<GraphRun> {
        let plan = self.active_plan(&stored.value)?;
        let attempt = StartedAttempt {
            run: stored.value.clone(),
            node: graph_node(&plan.value.graph, &node.value.node_id)?.clone(),
            prior_effect_uncertain: node.value.attempt > 1,
            execution: node.value,
            idempotency_key: None,
        };
        match end {
            Ok(output) => self.finish_success(stored, &attempt, output, None, false),
            Err(failure) => self.finish_failure(stored, &attempt, failure),
        }
    }

    fn mark_recovery_effect_unknown(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
    ) -> anyhow::Result<GraphRun> {
        let receipt = match node.value.effect_key.as_deref() {
            Some(key) => self.store.get_effect(&stored.value.run_id, key)?,
            None => None,
        };
        self.commit_effect_unknown(
            stored,
            node,
            receipt,
            "restart_effect_unknown",
            "process restarted while non-idempotent effect was in flight",
            json!({"reason": "processRestart"}),
            json!({"reason": "processRestart"}),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_effect_unknown(
        &self,
        stored: Stored<GraphRun>,
        node: Stored<NodeExecution>,
        receipt: Option<Stored<EffectReceipt>>,
        error_code: &str,
        error_msg: &str,
        suspension_payload: Value,
        event_payload: Value,
        clear_ready_node: bool,
    ) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        let mut execution = node.value;
        if clear_ready_node {
            run.ready_node_ids.retain(|ready| ready != &execution.node_id);
        }
        let now = now_u64();
        execution.status = NodeExecutionStatus::EffectUnknown;
        execution.completed_at_ts = Some(now);
        execution.error_code = Some(error_code.to_string());
        execution.error = Some(error_msg.to_string());
        run.status = GraphRunStatus::EffectUnknown;
        run.running_node_id = None;
        run.completed_at_ts = None;
        run.updated_at_ts = now;
        run.error = execution.error.clone();
        run.suspension = Some(GraphSuspension {
            reason: GraphSuspensionReason::EffectUnknown,
            node_id: execution.node_id.clone(),
            execution_id: Some(execution.execution_id.clone()),
            payload: suspension_payload,
        });
        let effect = receipt.map(|s| {
            let mut r = s.value;
            r.status = EffectReceiptStatus::Unknown;
            CasWrite::update(r, s.revision)
        });
        let events = append_events(
            &mut run,
            vec![
                EventSpec::node(RunEventKind::EffectUnknown, &execution.execution_id, event_payload),
                EventSpec::node(RunEventKind::RunSuspended, &execution.execution_id, json!({"reason": "effectUnknown"})),
            ],
        )?;
        Ok(self
            .store
            .commit_checkpoint(CasWrite::update(run, stored.revision), CasWrite::update(execution, node.revision), effect, events)?
            .value)
    }

    fn fail_inconsistent_recovery(&self, stored: Stored<GraphRun>, reason: &str) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        run.status = GraphRunStatus::Failed;
        run.running_node_id = None;
        run.error = Some(reason.to_string());
        run.updated_at_ts = now_u64();
        run.completed_at_ts = Some(run.updated_at_ts);
        let events = append_events(&mut run, vec![EventSpec::run(RunEventKind::RunFailed, json!({"reason": "restartRecovery", "error": reason}))])?;
        Ok(self.store.commit_run_events(CasWrite::update(run, stored.revision), events)?.value)
    }

    fn requeue_interrupted(&self, stored: Stored<GraphRun>, node: Stored<NodeExecution>) -> anyhow::Result<GraphRun> {
        let mut run = stored.value;
        let mut execution = node.value;
        let now = now_u64();
        execution.status = NodeExecutionStatus::Interrupted;
        execution.completed_at_ts = Some(now);
        execution.error_code = Some("process_restart".to_string());
        execution.error = Some("node interrupted by process restart".to_string());
        run.status = GraphRunStatus::Running;
        run.running_node_id = None;
        run.updated_at_ts = now;
        run.error = None;
        push_ready(&mut run.ready_node_ids, execution.node_id.clone());
        let events = append_events(
            &mut run,
            vec![
                EventSpec::node(RunEventKind::NodeFailed, &execution.execution_id, json!({"code": "processRestart", "retry": true})),
                EventSpec::node(RunEventKind::NodeReady, &execution.execution_id, json!({"nodeId": execution.node_id, "recovered": true})),
            ],
        )?;
        Ok(self
            .store
            .commit_checkpoint(CasWrite::update(run, stored.revision), CasWrite::update(execution, node.revision), None, events)?
            .value)
    }

    fn latest_running_execution(&self, run_id: &str, node_id: &str) -> anyhow::Result<Option<Stored<NodeExecution>>> {
        Ok(self
            .store
            .list_node_executions(run_id)?
            .into_iter()
            .filter(|e| e.value.node_id == node_id && e.value.status == NodeExecutionStatus::Running)
            .max_by_key(|e| e.value.attempt))
    }

    fn suspension_execution(
        &self,
        run_id: &str,
        suspension: &GraphSuspension,
        expected_status: NodeExecutionStatus,
    ) -> anyhow::Result<Option<Stored<NodeExecution>>> {
        let execution_id = suspension
            .execution_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("suspension has no execution_id"))?;
        let execution = self.store.get_node_execution(run_id, execution_id)?;
        if let Some(e) = execution.as_ref() {
            anyhow::ensure!(
                e.value.node_id == suspension.node_id && e.value.status == expected_status,
                "suspension execution '{}' does not match node '{}' and status {:?}",
                execution_id,
                suspension.node_id,
                expected_status
            );
        }
        Ok(execution)
    }

    fn active_plan(&self, run: &GraphRun) -> anyhow::Result<Stored<PlanRevision>> {
        self.store
            .get_plan(&run.run_id, run.active_plan_revision)?
            .ok_or_else(|| anyhow::anyhow!("active plan {} is missing for run {}", run.active_plan_revision, run.run_id))
    }

    async fn validate_resolved_effect_output(
        &self,
        expected_digest: &str,
        node: &super::model::GraphNode,
        output: &Value,
    ) -> anyhow::Result<()> {
        let encoded = serde_json::to_vec(output)?;
        anyhow::ensure!(
            encoded.len() <= MAX_NODE_OUTPUT_BYTES,
            "resolved effect output is {} bytes; maximum is {MAX_NODE_OUTPUT_BYTES}",
            encoded.len()
        );
        match &node.kind {
            NodeKind::Tool { tool_name, tool_schema_hash } => {
                let contracts = self.executor.current_tool_contracts().await?;
                anyhow::ensure!(
                    !expected_digest.is_empty() && tool_snapshot_digest(&contracts) == expected_digest,
                    "cannot validate resolved effect output against a different tool snapshot"
                );
                let contract = contracts
                    .iter()
                    .find(|c| c.name == *tool_name)
                    .ok_or_else(|| anyhow::anyhow!("cannot validate resolved effect output: tool '{tool_name}' is missing"))?;
                if let Some(expected) = tool_schema_hash.as_deref() {
                    anyhow::ensure!(
                        contract.schema_hash.as_deref() == Some(expected),
                        "cannot validate resolved effect output: tool '{tool_name}' contract hash mismatch"
                    );
                }
                Ok(validate_tool_output_schema(tool_name, &contract.output_schema, output, node.effect_class)?)
            }
            NodeKind::RestrictedAgent { output_schema: Some(schema), .. } => {
                validate_schema_instance("resolved restricted-agent output", schema, output)
            }
            _ => Ok(()),
        }
    }

    fn with_handles<T>(&self, run_id: &str, f: impl FnOnce(&mut RunHandles) -> T) -> T {
        let mut map = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        f(map.entry(run_id.to_string()).or_default())
    }

    fn run_lock(&self, run_id: &str) -> Arc<Mutex<()>> {
        self.with_handles(run_id, |h| h.run.clone())
    }

    fn drive_lock(&self, run_id: &str) -> Arc<Mutex<()>> {
        self.with_handles(run_id, |h| h.drive.clone())
    }

    fn cancellation_token(&self, run_id: &str) -> CancellationToken {
        self.with_handles(run_id, |h| h.cancel.clone())
    }

    fn replace_cancellation_token(&self, run_id: &str) {
        self.with_handles(run_id, |h| h.cancel = CancellationToken::new());
    }

    fn release_run_handles(&self, run_id: &str) {
        self.handles.lock().unwrap_or_else(|e| e.into_inner()).remove(run_id);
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
    prior_effect_uncertain: bool,
}

enum AttemptOutcome {
    Started(StartedAttempt),
    PreflightFailed {
        node_kind: NodeKind,
        result: GraphRun,
    },
}

enum DispatchResult {
    Completed(NodeExecutionOutput),
    Failed(NodeExecutionFailure),
    ApprovalRequired(String),
}

pub(super) struct EventSpec {
    kind: RunEventKind,
    node_execution_id: Option<String>,
    payload: Value,
}

impl EventSpec {
    pub(super) fn run(kind: RunEventKind, payload: Value) -> Self {
        Self { kind, node_execution_id: None, payload }
    }

    pub(super) fn node(kind: RunEventKind, execution_id: &str, payload: Value) -> Self {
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

fn execution_id(run_id: &str, revision: u32, node_id: &str, attempt: u32) -> String {
    format!("{run_id}:{revision}:{node_id}:{attempt}")
}

fn value_to_idempotency_key(value: Value) -> anyhow::Result<String> {
    match value {
        Value::String(v) if !v.is_empty() && v.len() <= 4_096 => Ok(v),
        Value::Number(v) => Ok(v.to_string()),
        Value::Bool(v) => Ok(v.to_string()),
        _ => anyhow::bail!("idempotency key must resolve to a non-empty scalar of at most 4096 bytes"),
    }
}

fn scoped_idempotency_key(effect_key: &str, business_key: &str) -> String {
    blake3::hash(format!("{effect_key}\0{business_key}").as_bytes())
        .to_hex()
        .to_string()
}

fn ensure_run_state_bound(state: &Value) -> anyhow::Result<()> {
    let len = serde_json::to_vec(state)?.len();
    anyhow::ensure!(
        len <= MAX_RUN_STATE_BYTES,
        "durable graph state is {len} bytes; maximum is {MAX_RUN_STATE_BYTES}"
    );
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
    let mult = 1_u64.checked_shl(attempt.saturating_sub(2).min(63)).unwrap_or(u64::MAX);
    let max = policy.max_backoff_ms.unwrap_or(super::validator::MAX_RETRY_BACKOFF_MS);
    Duration::from_millis(policy.initial_backoff_ms.saturating_mul(mult).min(max))
}

fn context_run(run: &GraphRun) -> crate::runtime::run::RunContext {
    crate::runtime::run::RunContext {
        run_id: run.run_id.clone(),
        session_id: run.session_id.clone(),
        topic_id: run.topic_id,
        parent_run_id: None,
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
    let mut canonical: Vec<_> = contracts
        .iter()
        .map(|c| canonicalize_json(serde_json::to_value(c).expect("tool contract serializes")))
        .collect();
    canonical.sort_by(|a, b| serde_json::to_vec(a).unwrap().cmp(&serde_json::to_vec(b).unwrap()));
    blake3::hash(&serde_json::to_vec(&canonical).unwrap())
        .to_hex()
        .to_string()
}

fn canonicalize_json(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_json).collect()),
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().map(|(k, v)| (k, canonicalize_json(v))).collect())
        }
        other => other,
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn validate_schema_instance(label: &str, schema: &Value, instance: &Value) -> anyhow::Result<()> {
    let validator = jsonschema::Validator::new(schema)
        .map_err(|error| anyhow::anyhow!("{label} schema is invalid: {error}"))?;
    validator
        .validate(instance)
        .map_err(|_| anyhow::anyhow!("{label} does not satisfy its JSON Schema"))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;

    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::super::model::{
        EdgeWhen, GraphEdge, GraphLimits, GraphNode, NodeInputBinding, Predicate,
        RetryPolicy, ValueBinding,
    };
    use super::super::planner::{
        GraphPlanner, GraphPlannerError, InitialPlanRequest, ReplanRequest, ReplanResult,
    };
    use super::super::MAX_NODE_INPUT_BYTES;
    use super::*;

    struct MockExecutor {
        queue: StdMutex<VecDeque<Result<NodeExecutionOutput, NodeExecutionFailure>>>,
        contracts: StdMutex<Vec<ToolContract>>,
        executed: StdMutex<Vec<String>>,
        gate: Option<(Arc<Notify>, Arc<Notify>)>,
    }

    impl MockExecutor {
        fn new(results: impl IntoIterator<Item = Result<NodeExecutionOutput, NodeExecutionFailure>>) -> Self {
            Self {
                queue: StdMutex::new(results.into_iter().collect()),
                contracts: StdMutex::new(Vec::new()),
                executed: StdMutex::new(Vec::new()),
                gate: None,
            }
        }

        fn gated(started: Arc<Notify>, release: Arc<Notify>) -> Self {
            Self {
                gate: Some((started, release)),
                ..Self::new([])
            }
        }

        fn with_contracts(self, contracts: Vec<ToolContract>) -> Self {
            *self.contracts.lock().unwrap() = contracts;
            self
        }
    }

    #[async_trait]
    impl GraphNodeExecutor for MockExecutor {
        async fn current_tool_contracts(&self) -> anyhow::Result<Vec<ToolContract>> {
            Ok(self.contracts.lock().unwrap().clone())
        }

        async fn execute(&self, req: NodeExecutionRequest) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.executed.lock().unwrap().push(req.node.node_id);
            if let Some((started, release)) = &self.gate {
                started.notify_one();
                release.notified().await;
            }
            self.queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(output(json!({"ok": true}))))
        }
    }

    struct MockPlanner {
        initial: GraphDefinition,
        replacement: GraphDefinition,
        evidence_node: Option<String>,
        only_run: Option<String>,
        plan_gate: Option<(Arc<Notify>, Arc<Notify>)>,
        replan_gate: Option<(Arc<Notify>, Arc<Notify>)>,
        seen: StdMutex<Vec<ReplanRequest>>,
        evidence_error: bool,
    }

    impl MockPlanner {
        fn simple(initial: GraphDefinition, replacement: GraphDefinition) -> Self {
            Self {
                initial,
                replacement,
                evidence_node: None,
                only_run: None,
                plan_gate: None,
                replan_gate: None,
                seen: StdMutex::new(Vec::new()),
                evidence_error: false,
            }
        }
    }

    #[async_trait]
    impl GraphPlanner for MockPlanner {
        async fn plan(&self, _: InitialPlanRequest) -> Result<GraphDefinition, GraphPlannerError> {
            if let Some((s, r)) = &self.plan_gate {
                s.notify_one();
                r.notified().await;
            }
            Ok(self.initial.clone())
        }

        async fn replan(&self, req: ReplanRequest) -> Result<ReplanResult, GraphPlannerError> {
            self.seen.lock().unwrap().push(req);
            if let Some((s, r)) = &self.replan_gate {
                s.notify_one();
                r.notified().await;
            }
            Ok(ReplanResult { graph: self.replacement.clone(), explanation: "replan".into() })
        }

        async fn consider_update(&self, req: ReplanRequest) -> Result<Option<ReplanResult>, GraphPlannerError> {
            if self.evidence_error {
                self.seen.lock().unwrap().push(req);
                return Err(GraphPlannerError::InvalidJson("unknown field `notes`".into()));
            }
            let match_node = self.evidence_node.as_deref();
            let selected = self.only_run.as_ref().is_none_or(|r| req.current_plan.run_id == *r);
            let change = req.current_plan.revision == 1
                && selected
                && match_node.is_some_and(|n| {
                    req.completed_executions.iter().any(|e| e.node_id == n && e.status == NodeExecutionStatus::Succeeded)
                });
            self.seen.lock().unwrap().push(req);
            Ok(change.then(|| ReplanResult { graph: self.replacement.clone(), explanation: "evidence update".into() }))
        }
    }

    fn setup(executor: Arc<dyn GraphNodeExecutor>) -> (tempfile::TempDir, GraphEngine) {
        let tmp = tempfile::tempdir().unwrap();
        let engine = engine_at(tmp.path().join("store"), executor);
        (tmp, engine)
    }

    fn engine_at(path: impl AsRef<Path>, executor: Arc<dyn GraphNodeExecutor>) -> GraphEngine {
        let runtime = Arc::new(crate::runtime::store::RuntimeStore::open(path).unwrap());
        GraphEngine::new(GraphStore::new(runtime), executor)
    }

    /// Recovers `engine`'s runs as a start does, over the stores they
    /// share; none of its runs made an agent call through the harness.
    async fn recover(engine: &GraphEngine) -> anyhow::Result<GraphRecoveryReport> {
        let runtime = engine.store().runtime().clone();
        let ledger = crate::harness::ledger::AttemptLedger::new(runtime.shared_state(), None);
        let runs = crate::runtime::run::RunEngine::new(runtime);
        engine.recover_incomplete(&CallRecords { ledger: &ledger, runs: &runs }).await
    }

    async fn start_attempt(engine: &GraphEngine, run_id: &str) -> StartedAttempt {
        let lock = engine.run_lock(run_id);
        let _guard = lock.lock().await;
        match engine.start_next_attempt(run_id).unwrap().unwrap() {
            AttemptOutcome::Started(a) => a,
            AttemptOutcome::PreflightFailed { .. } => panic!("expected Started attempt"),
        }
    }

    fn output(value: Value) -> NodeExecutionOutput {
        NodeExecutionOutput { context_sources: Vec::new(), output: value, external_receipt_id: None }
    }

    fn tool_contract(name: &str, desc: &str) -> ToolContract {
        ToolContract {
            name: name.into(),
            feature: crate::features::FeatureId::new("test/tool").unwrap(),
            description: desc.into(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            schema_hash: Some(format!("{name}-schema")),
            effect_class: EffectClass::ReadOnly,
            supports_idempotency: false,
        }
    }

    fn tool_node(id: &str, effect: EffectClass) -> GraphNode {
        GraphNode {
            node_id: id.into(),
            kind: NodeKind::Tool { tool_name: "fake".into(), tool_schema_hash: None },
            effect_class: effect,
            input_bindings: vec![NodeInputBinding {
                target_pointer: String::new(),
                value: ValueBinding::Literal { value: json!({"node": id}) },
            }],
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
        }
    }

    fn restricted_node(id: &str) -> GraphNode {
        GraphNode {
            node_id: id.into(),
            kind: NodeKind::RestrictedAgent {
                prompt: "Return an object".into(),
                allowed_tools: Vec::new(),
                output_schema: Some(json!({"type": "object"})),
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
        }
    }

    fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
        GraphEdge { edge_id: id.into(), from_node_id: from.into(), to_node_id: to.into(), when: EdgeWhen::Always }
    }

    fn graph(nodes: Vec<GraphNode>, edges: Vec<GraphEdge>) -> GraphDefinition {
        GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "test-graph".into(),
            entry_node_id: nodes.first().unwrap().node_id.clone(),
            terminal_node_ids: vec![nodes.last().unwrap().node_id.clone()],
            nodes,
            edges,
            limits: GraphLimits::default(),
        }
    }

    #[tokio::test]
    async fn linear_execution_detached_driver_and_128_node_ceiling() {
        let executor = Arc::new(MockExecutor::new([Ok(output(json!({"value": 1}))), Ok(output(json!({"value": 2})))]));
        let (_tmp, engine) = setup(executor);
        let def = graph(vec![tool_node("first", EffectClass::Pure), tool_node("second", EffectClass::Pure)], vec![edge("e", "first", "second")]);
        let run = engine.run(GraphRunRequest::new("thread", def, json!({}))).await.unwrap();
        assert_eq!((run.status, run.state.pointer("/nodes/first/value"), run.state.pointer("/nodes/second/value")), (GraphRunStatus::Completed, Some(&json!(1)), Some(&json!(2))));
        let events = engine.store().list_events(&run.run_id, None, usize::MAX).unwrap();
        assert!(events.iter().enumerate().all(|(i, e)| e.value.sequence == i as u64) && events.last().unwrap().value.kind == RunEventKind::RunCompleted);

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (_tmp2, detached) = setup(Arc::new(MockExecutor::gated(started.clone(), release.clone())));
        let mut req = GraphRunRequest::new("thread", graph(vec![tool_node("leaf", EffectClass::Pure)], vec![]), json!({}));
        req.run_id = Some("detached".into());
        let caller = tokio::spawn({ let e = detached.clone(); async move { e.run(req).await } });
        started.notified().await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while detached.store().get_run("detached").unwrap().unwrap().value.status != GraphRunStatus::Completed {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();

        let nodes: Vec<_> = (0..128).map(|i| tool_node(&format!("n-{i}"), EffectClass::Pure)).collect();
        let edges: Vec<_> = (1..128).map(|i| edge(&format!("e-{i}"), &format!("n-{}", i - 1), &format!("n-{i}"))).collect();
        let (_tmp3, ceiling) = setup(Arc::new(MockExecutor::new([])));
        let big = ceiling.run(GraphRunRequest::new("thread", graph(nodes, edges), json!({}))).await.unwrap();
        assert_eq!((big.status, ceiling.store().list_node_executions(&big.run_id).unwrap().len()), (GraphRunStatus::Completed, 128));
    }

    #[tokio::test]
    async fn retries_write_uncertainty_and_operator_effect_resolution() {
        let executor = Arc::new(MockExecutor::new([
            Err(NodeExecutionFailure::transient("network", "offline")),
            Ok(output(json!({"ok": true}))),
        ]));
        let (_tmp, engine) = setup(executor);
        let mut ro = tool_node("read", EffectClass::ReadOnly);
        ro.retry_policy.max_attempts = 2;
        let run = engine.run(GraphRunRequest::new("thread", graph(vec![ro], vec![]), json!({}))).await.unwrap();
        assert_eq!((run.status, engine.store().list_node_executions(&run.run_id).unwrap().len()), (GraphRunStatus::Completed, 2));

        let executor = Arc::new(MockExecutor::new([
            Err(NodeExecutionFailure::transient("network", "first may commit")),
            Err(NodeExecutionFailure::permanent("incompatible_tool", "changed before retry")),
        ]));
        let (_tmp2, e2) = setup(executor);
        let mut w = tool_node("write", EffectClass::IdempotentWrite);
        w.idempotency_key = Some(ValueBinding::Literal { value: json!("k") });
        w.retry_policy.max_attempts = 2;
        let unknown = e2.run(GraphRunRequest::new("thread", graph(vec![w], vec![]), json!({}))).await.unwrap();
        assert_eq!(unknown.status, GraphRunStatus::EffectUnknown);
        assert_eq!(e2.store().list_effects(&unknown.run_id).unwrap()[0].value.status, EffectReceiptStatus::Unknown);

        let schema_contract = ToolContract {
            output_schema: json!({"type": "object", "properties": {"receipt": {"type": "string"}}, "required": ["receipt"]}),
            ..tool_contract("fake", "test")
        };
        let executor = Arc::new(MockExecutor::new([
            Err(NodeExecutionFailure::effect_unknown("transport", "unknown")),
            Ok(output(json!({"receipt": "retry"}))),
        ]).with_contracts(vec![schema_contract]));
        let (_tmp3, e3) = setup(executor);
        let w2 = e3.run(GraphRunRequest::new("thread", graph(vec![tool_node("write", EffectClass::NonIdempotentWrite)], vec![]), json!({}))).await.unwrap();
        assert!(e3.resolve_effect(&w2.run_id, EffectResolution::Committed { output: json!({"receipt": 1}), external_receipt_id: None }).await.is_err());
        let retry = e3.resolve_effect(&w2.run_id, EffectResolution::NotCommitted { retry: true }).await.unwrap();
        assert_eq!(retry.status, GraphRunStatus::Running);
        let done = e3.run_to_completion(&w2.run_id).await.unwrap();
        assert_eq!((done.status, e3.store().list_node_executions(&w2.run_id).unwrap().len()), (GraphRunStatus::Completed, 2));
    }

    #[tokio::test]
    async fn cancelling_in_flight_or_recovered_write_preserves_effect_unknown() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (_tmp, engine) = setup(Arc::new(MockExecutor::gated(started.clone(), release.clone())));
        let mut w = tool_node("write", EffectClass::IdempotentWrite);
        w.idempotency_key = Some(ValueBinding::Literal { value: json!("k") });
        let mut req = GraphRunRequest::new("thread", graph(vec![w.clone()], vec![]), json!({}));
        req.run_id = Some("cw".into());
        let caller = tokio::spawn({ let e = engine.clone(); async move { e.run(req).await } });
        started.notified().await;
        let cancelled = engine.cancel("cw").await.unwrap();
        assert_eq!(cancelled.status, GraphRunStatus::EffectUnknown);
        release.notify_one();
        let _ = caller.await.unwrap().unwrap();
        assert_eq!(engine.store().get_run("cw").unwrap().unwrap().value.status, GraphRunStatus::EffectUnknown);

        let (_tmp2, e2) = setup(Arc::new(MockExecutor::new([])));
        let run = e2.create_run(GraphRunRequest::new("thread", graph(vec![w], vec![]), json!({}))).await.unwrap();
        start_attempt(&e2, &run.run_id).await;
        assert_eq!(recover(&e2).await.unwrap().resumable_run_ids, vec![run.run_id.clone()]);
        let after = e2.cancel(&run.run_id).await.unwrap();
        assert_eq!(after.status, GraphRunStatus::EffectUnknown);
        assert_eq!(e2.store().list_effects(&run.run_id).unwrap()[0].value.status, EffectReceiptStatus::Unknown);
    }

    #[tokio::test]
    async fn size_bounds_and_preflight_idempotency_fail_closed() {
        let oversized = "x".repeat(MAX_NODE_OUTPUT_BYTES);
        let (_tmp, engine) = setup(Arc::new(MockExecutor::new([Ok(output(json!(oversized)))])));
        let r = engine.run(GraphRunRequest::new("thread", graph(vec![tool_node("large", EffectClass::Pure)], vec![]), json!({}))).await.unwrap();
        assert_eq!((r.status, engine.store().list_node_executions(&r.run_id).unwrap()[0].value.error_code.as_deref()), (GraphRunStatus::Failed, Some("output_too_large")));

        let (_tmp2, e2) = setup(Arc::new(MockExecutor::new([])));
        let mut big_in = tool_node("bounded", EffectClass::ReadOnly);
        big_in.input_bindings = vec![NodeInputBinding { target_pointer: "/p".into(), value: ValueBinding::Literal { value: Value::String("x".repeat(MAX_NODE_INPUT_BYTES + 1)) } }];
        let r2 = e2.run(GraphRunRequest::new("thread", graph(vec![big_in], vec![]), json!({}))).await.unwrap();
        assert_eq!((r2.status, e2.store().list_node_executions(&r2.run_id).unwrap()[0].value.error_code.as_deref()), (GraphRunStatus::Failed, Some("input_too_large")));

        let mut approval = restricted_node("approve");
        approval.kind = NodeKind::Approval { prompt: "Continue?".into() };
        let suspended = e2.run(GraphRunRequest::new("thread", graph(vec![approval], vec![]), json!({}))).await.unwrap();
        let failed = e2.resolve_approval(&suspended.run_id, true, json!({"note": oversized})).await.unwrap();
        assert_eq!(failed.status, GraphRunStatus::Failed);

        let (_tmp3, e3) = setup(Arc::new(MockExecutor::new([])));
        let mut producer = tool_node("producer", EffectClass::ReadOnly);
        producer.output_pointer = Some("/custom".into());
        let mut writer = tool_node("writer", EffectClass::IdempotentWrite);
        writer.retry_policy.max_attempts = 2;
        writer.idempotency_key = Some(ValueBinding::Literal { value: json!("writer-key") });
        writer.input_bindings = vec![NodeInputBinding { target_pointer: String::new(), value: ValueBinding::State { pointer: "/custom".into() } }];
        let run = e3.create_run(GraphRunRequest::new("thread", graph(vec![producer, writer], vec![edge("e", "producer", "writer")]), json!({}))).await.unwrap();
        let _ = e3.step(&run.run_id).await.unwrap();
        let first = start_attempt(&e3, &run.run_id).await;
        let first_hash = first.execution.input_hash.clone();
        let stored = e3.store().get_run(&run.run_id).unwrap().unwrap();
        e3.finish_failure(stored, &first, NodeExecutionFailure::transient("retry", "retry")).unwrap();
        let stored = e3.store().get_run(&run.run_id).unwrap().unwrap();
        let mut changed = stored.value;
        changed.state["custom"]["node"] = json!("mutated");
        changed.state_revision += 1;
        changed.updated_at_ts = now_u64();
        let evs = append_events(&mut changed, vec![EventSpec::run(RunEventKind::RunResumed, json!({}))]).unwrap();
        e3.store().commit_run_events(CasWrite::update(changed, stored.revision), evs).unwrap();
        let failed = e3.step(&run.run_id).await.unwrap();
        assert_eq!(failed.status, GraphRunStatus::EffectUnknown);
        let receipt = &e3.store().list_effects(&run.run_id).unwrap()[0].value;
        assert_eq!((receipt.request_hash.as_str(), receipt.status), (first_hash.as_str(), EffectReceiptStatus::Unknown));

        let mut bad_key = tool_node("bad", EffectClass::IdempotentWrite);
        bad_key.idempotency_key = Some(ValueBinding::Input { pointer: "/obj".into() });
        let r4 = e3.run(GraphRunRequest::new("thread", graph(vec![bad_key], vec![]), json!({"obj": {"bad": 1}}))).await.unwrap();
        assert_eq!((r4.status, e3.store().list_effects(&r4.run_id).unwrap()[0].value.status), (GraphRunStatus::Failed, EffectReceiptStatus::NotCommitted));
    }

    #[tokio::test]
    async fn approval_guard_skip_and_restart_recovery_contracts() {
        let executor = Arc::new(MockExecutor::new([Ok(output(json!({"path": "yes"}))), Ok(output(json!({"done": true})))]));
        let (_tmp, engine) = setup(executor);
        let guard = GraphNode {
            node_id: "guard".into(),
            kind: NodeKind::Guard { predicate: Predicate::Truthy { value: ValueBinding::Input { pointer: "/takeYes".into() } } },
            effect_class: EffectClass::Pure, input_bindings: vec![], output_pointer: None, idempotency_key: None, retry_policy: RetryPolicy::default(), timeout_ms: None,
        };
        let bv = ValueBinding::NodeOutput { node_id: "guard".into(), pointer: "/matched".into() };
        let def = graph(
            vec![guard, tool_node("yes", EffectClass::Pure), tool_node("no", EffectClass::Pure), tool_node("after", EffectClass::Pure)],
            vec![
                GraphEdge { edge_id: "gy".into(), from_node_id: "guard".into(), to_node_id: "yes".into(), when: EdgeWhen::Predicate { predicate: Predicate::Truthy { value: bv.clone() } } },
                GraphEdge { edge_id: "gn".into(), from_node_id: "guard".into(), to_node_id: "no".into(), when: EdgeWhen::Predicate { predicate: Predicate::Not { predicate: Box::new(Predicate::Truthy { value: bv }) } } },
                edge("ya", "yes", "after"),
                edge("na", "no", "after"),
            ],
        );
        let run = engine.run(GraphRunRequest::new("thread", def, json!({"takeYes": true}))).await.unwrap();
        assert_eq!((run.status, run.state.pointer("/_graph/skippedNodes/0")), (GraphRunStatus::Completed, Some(&json!("no"))));

        let mut app = restricted_node("approve");
        app.kind = NodeKind::Approval { prompt: "Continue?".into() };
        let s = engine.run(GraphRunRequest::new("thread", graph(vec![app], vec![]), json!({}))).await.unwrap();
        assert_eq!(s.status, GraphRunStatus::Suspended);
        let done = engine.resolve_approval(&s.run_id, true, json!({"by": "owner"})).await.unwrap();
        assert_eq!((done.status, done.state.pointer("/nodes/approve/approved")), (GraphRunStatus::Completed, Some(&Value::Bool(true))));

        let (_tmp2, e2) = setup(Arc::new(MockExecutor::new([Ok(output(json!({"ok": true})))])));
        let safe = e2.create_run(GraphRunRequest::new("thread", graph(vec![tool_node("read", EffectClass::ReadOnly)], vec![]), json!({}))).await.unwrap();
        start_attempt(&e2, &safe.run_id).await;
        assert_eq!(recover(&e2).await.unwrap().resumed, 1);
        assert_eq!(e2.run_to_completion(&safe.run_id).await.unwrap().status, GraphRunStatus::Completed);

        let write = e2.create_run(GraphRunRequest::new("thread", graph(vec![tool_node("write", EffectClass::NonIdempotentWrite)], vec![]), json!({}))).await.unwrap();
        start_attempt(&e2, &write.run_id).await;
        assert_eq!(recover(&e2).await.unwrap().effect_unknown, 1);
        assert_eq!(e2.store().get_run(&write.run_id).unwrap().unwrap().value.status, GraphRunStatus::EffectUnknown);
    }

    #[tokio::test]
    async fn parent_child_cancel_and_orphan_recovery() {
        let (_tmp, engine) = setup(Arc::new(MockExecutor::new([])));
        let ro_def = graph(vec![tool_node("read", EffectClass::ReadOnly)], vec![]);
        let parent = engine.create_run(GraphRunRequest::new("thread", ro_def.clone(), json!({}))).await.unwrap();
        let mut creq = GraphRunRequest::new("thread", ro_def.clone(), json!({}));
        creq.parent_run_id = Some(parent.run_id.clone());
        let child = engine.create_run(creq).await.unwrap();
        assert_eq!(engine.cancel(&parent.run_id).await.unwrap().status, GraphRunStatus::Cancelled);
        assert_eq!(engine.store().get_run(&child.run_id).unwrap().unwrap().value.status, GraphRunStatus::Cancelled);

        let wparent = engine.create_run(GraphRunRequest::new("thread", graph(vec![tool_node("w", EffectClass::NonIdempotentWrite)], vec![]), json!({}))).await.unwrap();
        let mut c2req = GraphRunRequest::new("thread", ro_def, json!({}));
        c2req.parent_run_id = Some(wparent.run_id.clone());
        let c2 = engine.create_run(c2req).await.unwrap();
        start_attempt(&engine, &wparent.run_id).await;
        let rep = recover(&engine).await.unwrap();
        assert_eq!((rep.effect_unknown, rep.resumed), (1, 0));
        assert_eq!(engine.store().get_run(&c2.run_id).unwrap().unwrap().value.status, GraphRunStatus::Cancelled);
    }

    #[tokio::test]
    async fn snapshot_mismatch_suspend_resume_and_replan_flows() {
        let executor = Arc::new(MockExecutor::new([Ok(output(json!({"ok": true})))]).with_contracts(vec![tool_contract("read", "original")]));
        let (_tmp, engine) = setup(executor.clone());
        let run = engine.create_run(GraphRunRequest::new("thread", graph(vec![tool_node("read", EffectClass::ReadOnly)], vec![]), json!({}))).await.unwrap();
        *executor.contracts.lock().unwrap() = vec![tool_contract("read", "replacement")];
        let suspended = engine.run_to_completion(&run.run_id).await.unwrap();
        assert_eq!(suspended.suspension.unwrap().reason, GraphSuspensionReason::IncompatibleTool);
        assert!(engine.resume(&run.run_id).await.unwrap_err().to_string().contains("mismatch remains"));
        *executor.contracts.lock().unwrap() = vec![tool_contract("read", "original")];
        engine.resume(&run.run_id).await.unwrap();
        assert_eq!(engine.run_to_completion(&run.run_id).await.unwrap().status, GraphRunStatus::Completed);

        let initial = graph(vec![restricted_node("first")], vec![]);
        let replacement = graph(vec![restricted_node("second")], vec![]);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let planner = Arc::new(MockPlanner {
            initial: initial.clone(),
            replacement: replacement.clone(),
            evidence_node: None,
            only_run: None,
            plan_gate: Some((started.clone(), release.clone())),
            replan_gate: None,
            seen: StdMutex::new(Vec::new()),
            evidence_error: false,
        });
        let exec2 = Arc::new(MockExecutor::new([
            Err(NodeExecutionFailure::permanent("bad", "fail")),
            Ok(output(json!({"ok": true}))),
        ]).with_contracts(vec![tool_contract("read", "plan")]));
        let (_tmp2, mut e2) = setup(exec2.clone());
        e2 = e2.with_planner(planner);
        let task = tokio::spawn({
            let e = e2.clone();
            async move {
                let features = e.feature_snapshot.read().await.clone();
                let run = crate::runtime::run::RunContext::external("thread", "planned", &features);
                let (request, contracts) = e.prepare_planned_run(run, "read".into(), json!({}), Vec::new()).await?;
                let created = e.create_run_with_contracts(request, &contracts).await?;
                e.drive_to_completion(&created.run_id).await
            }
        });
        started.notified().await;
        *exec2.contracts.lock().unwrap() = vec![tool_contract("read", "changed")];
        release.notify_one();
        let mismatch = task.await.unwrap().unwrap();
        assert_eq!(mismatch.status, GraphRunStatus::Suspended);

        let write = tool_node("write", EffectClass::NonIdempotentWrite);
        let rename_init = graph(vec![write.clone(), restricted_node("finish")], vec![edge("e", "write", "finish")]);
        let mut renamed = write;
        renamed.node_id = "renamed".into();
        let rename_repl = graph(vec![renamed, restricted_node("finish")], vec![edge("e", "renamed", "finish")]);
        let mut fake_write = tool_contract("fake", "write");
        fake_write.effect_class = EffectClass::NonIdempotentWrite;
        fake_write.schema_hash = None;
        let (_tmp3, base) = setup(Arc::new(MockExecutor::new([]).with_contracts(vec![fake_write])));
        let e3 = base.with_planner(Arc::new(MockPlanner {
            evidence_node: Some("write".into()),
            ..MockPlanner::simple(rename_init.clone(), rename_repl)
        }));
        let replay = e3.run(GraphRunRequest::new("thread", rename_init, json!({}))).await.unwrap();
        assert_eq!(replay.status, GraphRunStatus::Failed);
        assert!(e3.store().list_node_executions(&replay.run_id).unwrap().iter().any(|e| e.value.error_code.as_deref() == Some("completed_effect_replay")));
    }

    #[tokio::test]
    async fn a_failed_evidence_check_keeps_the_plan_and_the_run_completes() {
        let executor = Arc::new(MockExecutor::new([Ok(output(json!({"ok": true}))), Ok(output(json!({"ok": true})))]));
        let (_tmp, base) = setup(executor);
        let initial = graph(vec![restricted_node("first"), restricted_node("second")], vec![edge("e", "first", "second")]);
        let planner = Arc::new(MockPlanner { evidence_error: true, ..MockPlanner::simple(initial.clone(), initial.clone()) });
        let engine = base.with_planner(planner.clone());
        let run = engine.run(GraphRunRequest::new("thread", initial, json!({}))).await.unwrap();
        assert_eq!((run.status, run.active_plan_revision), (GraphRunStatus::Completed, 1));
        assert!(!planner.seen.lock().unwrap().is_empty(), "the evidence check ran");
        let events = engine.store().list_events(&run.run_id, None, 100).unwrap();
        assert!(events.iter().any(|e| e.value.kind == RunEventKind::EvidenceConsidered && e.value.payload["error"].is_string()));
    }

    #[tokio::test]
    async fn a_restart_during_an_evidence_check_resumes_the_run() {
        let (_tmp, engine) = setup(Arc::new(MockExecutor::new([])));
        let run = engine.create_run(GraphRunRequest::new("thread", graph(vec![restricted_node("only")], vec![]), json!({}))).await.unwrap();
        let stored = engine.store().get_run(&run.run_id).unwrap().unwrap();
        let mut checking = stored.value;
        checking.status = GraphRunStatus::Replanning;
        checking.context.pending_evidence = Some("only-execution".into());
        let events = append_events(&mut checking, vec![EventSpec::run(RunEventKind::ReplanStarted, json!({}))]).unwrap();
        engine.store().commit_run_events(CasWrite::update(checking, stored.revision), events).unwrap();
        let report = recover(&engine).await.unwrap();
        assert!(report.resumable_run_ids.contains(&run.run_id));
        let recovered = engine.store().get_run(&run.run_id).unwrap().unwrap().value;
        assert_eq!((recovered.status, recovered.context.pending_evidence.as_deref()), (GraphRunStatus::Running, Some("only-execution")));
    }

    #[tokio::test]
    async fn stale_context_references_fail_new_and_running_runs() {
        use mmdb::context::{HistoryKind, TurnKind, TurnMark};
        use mmdb::{Actor, Database, OperationId};
        let temp = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(temp.path().join("ctx")).unwrap());
        let rt = Arc::new(crate::runtime::store::RuntimeStore::open(temp.path().join("rt")).unwrap());
        let ctx = crate::runtime::context::ContextCoordinator::new(db.clone(), rt.clone()).unwrap();
        let arun = crate::runtime::run::RunContext::chat("p", &FeatureSnapshot::default());
        let orig = ctx.append_once(&arun, "init".into(), HistoryKind::UserMessage, json!("orig")).await.unwrap();
        let notice = TurnMark::once(TurnKind::Notice);
        let up = ctx.append_marked(&arun, notice.clone(), "up".into(), HistoryKind::Notice, json!("up"), vec![orig.pin.clone()]).await.unwrap().pin;
        let dep = ctx.append_marked(&arun, notice, "dep".into(), HistoryKind::Notice, json!("dep"), vec![up.clone()]).await.unwrap().pin;
        let rec_exec = Arc::new(MockExecutor::new([]));
        let e3 = GraphEngine::new(GraphStore::new(rt), rec_exec.clone()).with_context(ctx.clone());
        let mut sreq = GraphRunRequest::new("p", graph(vec![restricted_node("work")], vec![]), json!({}));
        sreq.context.references = vec![dep];
        let srun = e3.create_run(sreq.clone()).await.unwrap();
        // Retracting the record `dep` copied from makes `dep` stale too.
        db.context(ctx.access(None, Actor::User)).unwrap().retract(OperationId::new(), up).unwrap();
        assert!(e3.create_run(sreq).await.is_err());
        assert_eq!((e3.step(&srun.run_id).await.unwrap().status, rec_exec.executed.lock().unwrap().is_empty()), (GraphRunStatus::Failed, true));
    }

    /// A Work graph tells what became of the round call that drove it once
    /// nothing of it runs and nothing it did is in doubt beyond its
    /// question: settled, or asking its owner; it carries its tool leaves'
    /// actions only for the round attempt that drives it, and the leaf in
    /// doubt is its question's. Anything else in doubt, or a node running,
    /// and it cannot tell.
    #[tokio::test]
    async fn a_work_graph_tells_what_became_of_the_round_call_that_drove_it() {
        use crate::work::ChildDecision;
        use miumiu_contracts::harness::AttemptKey;
        use super::super::model::{RoundAttempt, WorkGraphOwner};
        let attempt = AttemptKey { run_id: "round".into(), attempt_id: "round-attempt".into(), fence: 1 };
        let earlier = AttemptKey { attempt_id: "earlier-attempt".into(), ..attempt.clone() };
        // The graphs run standalone; the owner a Work records is put on the
        // run as read, naming the round attempt that drove it.
        let driven_by = |mut run: GraphRun, by: &AttemptKey| {
            run.work_owner = Some(WorkGraphOwner {
                tool_roles: None,
                tools: Default::default(),
                mode: miumiu_core::work::WorkOrchestration::Graph,
                binding: miumiu_core::WorkBinding {
                    work_id: miumiu_core::WorkId::new(),
                    cycle_no: 1,
                    assignment_id: miumiu_core::AssignmentId::new(),
                    assignment_generation: 1,
                },
                root_run_id: "round".into(),
                invocation_id: "plan-it".into(),
                spec_revision: 1,
                control_revision: 1,
                environment_id: None,
                request_digest: "request".into(),
                round: RoundAttempt { attempt: by.clone(), mode: Default::default() },
            });
            run
        };
        let only_execution = |engine: &GraphEngine, run: &GraphRun| {
            engine.store().list_node_executions(&run.run_id).unwrap().remove(0).value.execution_id
        };

        // A write that failed with no effect: settled.
        let (_tmp, failing) = setup(Arc::new(MockExecutor::new([Err(NodeExecutionFailure::permanent("leaf_not_admitted", "never ran"))])));
        let failed = failing.run(GraphRunRequest::new("thread", graph(vec![tool_node("write", EffectClass::NonIdempotentWrite)], vec![]), json!({}))).await.unwrap();
        assert_eq!(failed.status, GraphRunStatus::Failed);
        let leaf = leaf_action(&only_execution(&failing, &failed));
        let carried = CarriedLeaves { actions: [leaf.clone()].into(), in_doubt: None };
        let store = failing.store();
        assert_eq!(store.work_call_settlement(&driven_by(failed.clone(), &attempt), &attempt).unwrap(), WorkCallSettlement::Settled(carried));
        assert_eq!(
            store.work_call_settlement(&driven_by(failed, &earlier), &attempt).unwrap(),
            WorkCallSettlement::Settled(CarriedLeaves::default()),
            "a graph another attempt drives carries none of this attempt's leaves"
        );

        // A write in doubt: the graph asks whether it happened, and its leaf's doubt is that question.
        let (_tmp, doubting) = setup(Arc::new(MockExecutor::new([Err(NodeExecutionFailure::effect_unknown("transport", "unknown"))])));
        let unknown = doubting.run(GraphRunRequest::new("thread", graph(vec![tool_node("write", EffectClass::NonIdempotentWrite)], vec![]), json!({}))).await.unwrap();
        assert_eq!(unknown.status, GraphRunStatus::EffectUnknown);
        let execution = only_execution(&doubting, &unknown);
        let decision = ChildDecision {
            run_id: unknown.run_id.clone(),
            plan_revision: unknown.active_plan_revision,
            execution_id: execution.clone(),
            reason: GraphSuspensionReason::EffectUnknown,
        };
        let carried = CarriedLeaves { actions: [leaf_action(&execution)].into(), in_doubt: Some(leaf_action(&execution)) };
        assert_eq!(doubting.store().work_call_settlement(&driven_by(unknown.clone(), &attempt), &attempt).unwrap(), WorkCallSettlement::Asks(decision, carried));
        let mut unasked = driven_by(unknown, &attempt);
        unasked.suspension = None;
        assert_eq!(
            doubting.store().work_call_settlement(&unasked, &attempt).unwrap(),
            WorkCallSettlement::CannotTell,
            "an effect in doubt that is not the graph's question"
        );

        // An approval step: the graph asks for it; it is no tool leaf.
        let (_tmp, approving) = setup(Arc::new(MockExecutor::new([])));
        let mut approval = restricted_node("approve");
        approval.kind = NodeKind::Approval { prompt: "Continue?".into() };
        let suspended = approving.run(GraphRunRequest::new("thread", graph(vec![approval], vec![]), json!({}))).await.unwrap();
        let decision = pending_decision(&suspended).unwrap();
        assert_eq!(decision.reason, GraphSuspensionReason::Approval);
        assert_eq!(
            approving.store().work_call_settlement(&driven_by(suspended, &attempt), &attempt).unwrap(),
            WorkCallSettlement::Asks(decision, CarriedLeaves::default())
        );

        // A write running, its receipt prepared: it cannot tell.
        let (_tmp, running) = setup(Arc::new(MockExecutor::new([])));
        let created = running.create_run(GraphRunRequest::new("thread", graph(vec![tool_node("write", EffectClass::NonIdempotentWrite)], vec![]), json!({}))).await.unwrap();
        start_attempt(&running, &created.run_id).await;
        let mid_flight = running.store().get_run(&created.run_id).unwrap().unwrap().value;
        assert_eq!(running.store().list_effects(&created.run_id).unwrap()[0].value.status, EffectReceiptStatus::Prepared);
        assert_eq!(running.store().work_call_settlement(&driven_by(mid_flight, &attempt), &attempt).unwrap(), WorkCallSettlement::CannotTell);
    }

    #[test]
    fn unit_invariants_retry_state_idempotency_and_digest() {
        let a = ToolContract { input_schema: json!({"b": 1, "a": 2}), ..tool_contract("first", "f") };
        let b = ToolContract { input_schema: json!({"a": 2, "b": 1}), ..tool_contract("first", "f") };
        let c = tool_contract("second", "s");
        assert_eq!(tool_snapshot_digest(&[a, c.clone()]), tool_snapshot_digest(&[c, b]));
        let policy = RetryPolicy { max_attempts: 8, initial_backoff_ms: 100, max_backoff_ms: Some(250) };
        assert_eq!((retry_backoff(&policy, 1), retry_backoff(&policy, 2), retry_backoff(&policy, 3), retry_backoff(&policy, u32::MAX)), (Duration::ZERO, Duration::from_millis(100), Duration::from_millis(200), Duration::from_millis(250)));
        assert!(ensure_run_state_bound(&Value::String("x".repeat(MAX_RUN_STATE_BYTES + 1))).is_err());
        let e1 = stable_effect_key("r1", 1, "w");
        let e2 = stable_effect_key("r2", 1, "w");
        assert_ne!(scoped_idempotency_key(&e1, "op"), scoped_idempotency_key(&e2, "op"));
    }
}
