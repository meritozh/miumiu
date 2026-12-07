//! The owning execution boundary: work commands and actual dispatch admission
//! take the same short control lock. No lock is held while awaiting effects.
use super::{
    contracts::*,
    engine::{digest, now_ms, WorkEngine},
    model::*,
    store::round_key,
    transition,
};
use crate::{
    agent::types::TokenUsage,
    runtime::{
        execution::*,
        run::{ReservedStart, RunContext, RunEngine, RunGuard, RunKind},
    },
    tools::registry::ToolRegistry,
};
use miumiu_core::WorkId;
use mmdb::{context::RecordPin, native_memory::OperationId};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Default)]
pub(super) struct WorkControl {
    state: Option<WorkState>,
    pub(super) uncertain: Option<OperationId>,
}

/// A dispatch reservation can be queried/replayed freely. It grants no right to
/// execute. Only claim_execution can return a non-copyable start.
pub(crate) struct WorkExecutionStart {
    pub review: Option<super::harness::WorkReview>,
    pub run: RunGuard,
    pub input: ExecutionInput,
    pub scope: Arc<ExecutionScope>,
    pub started_at: Instant,
}

impl WorkEngine {
    /// All work-owned blocking jobs retain a lease even if their caller is
    /// cancelled. The driver drains these jobs after joining async execution.
    pub(super) async fn blocking<T: Send + 'static>(
        &self,
        call: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        self.activity.run(call).await?
    }
    pub(super) async fn quiesce(&self) {
        self.activity.drain().await;
    }

    pub(super) fn gate(&self, id: WorkId) -> Arc<Mutex<WorkControl>> {
        let mut gates = self.control.lock().unwrap_or_else(|e| e.into_inner());
        // Keep active owners and uncertain commits. Idle, settled gates can be
        // rebuilt from durable state; the registry need not grow with history.
        gates.retain(|_, gate| {
            Arc::strong_count(gate) > 1
                || gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .uncertain
                    .is_some()
        });
        gates.entry(id).or_default().clone()
    }

    pub(super) fn refresh_control(
        &self,
        gate: &mut WorkControl,
        operation: OperationId,
        result: &WorkResult<WorkReceipt>,
    ) {
        match result {
            Ok(receipt) => {
                if gate.uncertain == Some(operation) {
                    gate.uncertain = None;
                }
                match self.store.work(receipt.work_id) {
                    Ok(state) => gate.state = Some(state),
                    Err(_) => gate.uncertain = Some(operation),
                }
            }
            Err(WorkError::CommitUnknown { .. } | WorkError::Storage(_)) => {
                gate.uncertain = Some(operation)
            }
            _ => {}
        }
    }

    pub(crate) fn reserve_execution(
        &self,
        runs: &RunEngine,
        request: InternalCommand,
    ) -> WorkResult<ExecutionInput> {
        let InternalAction::ReserveRound {
            binding, run_id, ..
        } = &request.action
        else {
            return Err(WorkError::Invalid("expected a round reservation"));
        };
        let id = request.work_id;
        let gate = self.gate(id);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let op = request.operation_id;
        let hash = digest(&("execution_reservation", &request))?;
        if let Some(receipt) = self.store.replay(op, &hash)? {
            let result = Ok(receipt);
            self.refresh_control(&mut control, op, &result);
            return runs
                .reserved_input(run_id)
                .map_err(|e| WorkError::Corrupt(e.to_string()));
        }
        if control.uncertain.is_some() {
            return Err(WorkError::Blocked("control commit requires reconciliation"));
        }
        let mut snapshot = self.snapshot(id, request.expected_revision)?;
        self.load_execution(&mut snapshot, &request.action)?;
        self.verify_execution_sources(&snapshot, &request.action)?;
        let assignment: Assignment = self
            .store
            .require::<Assignment>(&format!("work/{id}/assignment/{}", binding.assignment_id))?
            .value;
        if runs
            .work_session_owner(&assignment.session_id)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?
            .is_none()
        {
            let context = self
                .context
                .context(self.access.clone())
                .map_err(WorkError::SourceUnavailable)?;
            if context
                .history_position(&assignment.session_id)
                .map_err(WorkError::SourceUnavailable)?
                > 0
            {
                return Err(WorkError::Invalid(
                    "work cannot take over existing session originals",
                ));
            }
        }
        let features = &snapshot.spec.definition.mandate.features;
        let mut run = RunContext::chat(&assignment.session_id, features);
        run.kind = RunKind::Work;
        run.run_id = run_id.clone();
        run.work = Some(*binding);
        let continuation_sources = match snapshot.state.current_continuation() {
            Some(cp) if cp.child.is_none() => {
                let report: ReportProposal = self
                    .store
                    .require::<ReportProposal>(&super::store::report_key(id, &cp.run_id))?
                    .value;
                super::transition::report_sources(&report.draft)
                    .into_iter()
                    .collect()
            }
            _ => Vec::new(),
        };
        let input = ExecutionInput {
            plan_grant: snapshot
                .state
                .personal_goal
                .as_ref()
                .and_then(|g| g.review_source.clone()),
            predecessor_run: snapshot
                .state
                .current_continuation()
                .map(|cp| cp.run_id.clone()),
            continuation_sources,
            resume_child: snapshot
                .state
                .current_continuation()
                .and_then(|cp| cp.child.as_ref())
                .map(|child| child.id.clone()),
            environment_id: assignment.environment_id.clone(),
            schema_version: 1,
            run,
            spec_revision: snapshot.state.spec_revision,
            control_revision: snapshot.state.control_revision,
            goal: snapshot.spec.definition.goal.clone(),
            constraints: snapshot
                .spec
                .definition
                .constraints
                .iter()
                .cloned()
                .chain(
                    snapshot
                        .spec
                        .definition
                        .personal_goal
                        .iter()
                        .map(|p| p.plan.clone()),
                )
                .collect(),
            requirements: snapshot
                .spec
                .definition
                .requirements
                .iter()
                .map(|r| (r.key.clone(), r.description.clone()))
                .collect(),
            inputs: snapshot
                .inputs
                .iter()
                .map(|i| ExecutionSource {
                    input_id: i.value.sequence,
                    source: i.value.source.clone(),
                    purpose: match i.value.purpose {
                        InputPurpose::Instruction => ExecutionInputPurpose::Instruction,
                        InputPurpose::Material => ExecutionInputPurpose::Material,
                        InputPurpose::Answer => ExecutionInputPurpose::Answer,
                    },
                })
                .collect(),
        };
        super::usage::check_block(
            self.store
                .usage(id)?
                .blocked(&snapshot.spec.definition.mandate.budget),
        )?;
        let reservation = runs
            .reserve_work(&input)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        let change = transition::internal(&snapshot, &request.action, now_ms(), true)?;
        let result = self.commit_reserved(
            Some(&snapshot.state),
            &change,
            op,
            &hash,
            Some(&reservation),
        );
        self.refresh_control(&mut control, op, &result);
        result?;
        Ok(input)
    }

    pub(crate) fn claim_execution(
        self: &Arc<Self>,
        runs: &RunEngine,
        registry: &ToolRegistry,
        input: ExecutionInput,
        tools: Vec<ExecutionTool>,
    ) -> anyhow::Result<Option<WorkExecutionStart>> {
        anyhow::ensure!(
            runs.shares_state(&self.store.state),
            "run claim belongs to another store"
        );
        let binding = input
            .run
            .work
            .ok_or_else(|| anyhow::anyhow!("work binding is missing"))?;
        let gate = self.gate(binding.work_id);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let claimed = runs.work_claimed(&input)?;
        let claim_operation =
            crate::runtime::context::operation_id(&format!("work-claim:{}", input.run.run_id));
        if control.uncertain == Some(claim_operation) {
            control.uncertain = None;
        }
        if claimed {
            return Ok(None);
        }
        let state = self.store.work(binding.work_id)?;
        let spec = self.store.spec(binding.work_id, state.spec_revision)?;
        validate(&state, &input)?;
        anyhow::ensure!(
            control.uncertain.is_none(),
            "control commit requires reconciliation"
        );
        let context = self.context.context(self.access.clone())?;
        let sources = spec
            .sources()
            .into_iter()
            .chain(input.guard_sources())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let _sources = context.validate_current_guard(&sources, None, None)?;
        // Construct and validate the restricted scope before consuming the only
        // claim. Its authority remains inactive until the claim is durable.
        let prior = self.store.usage(binding.work_id)?;
        let started_at = Instant::now();
        let authority = Arc::new(WorkAuthority {
            engine: self.clone(),
            gate: gate.clone(),
            input: input.clone(),
            started_at,
            remaining_ms: spec
                .definition
                .mandate
                .budget
                .max_active_ms
                .map(|max| max.saturating_sub(prior.active_ms)),
        });
        for grant in &tools {
            let orchestration = match grant.operation {
                Some(ExecutionOperation::Graph) => Some(WorkOrchestration::Graph),
                Some(ExecutionOperation::Delegate) => Some(WorkOrchestration::Delegate),
                _ => None,
            };
            if let Some(mode) = orchestration {
                anyhow::ensure!(
                    crate::work::contracts::orchestration_compiled(mode)
                        && spec.definition.mandate.orchestration.contains(&mode)
                        && grant.tool.feature.as_str() == mode.feature(),
                    "child execution outside work mandate"
                );
                continue;
            }
            if let Some(
                op @ (ExecutionOperation::ProjectRead
                | ExecutionOperation::ProjectWrite
                | ExecutionOperation::ProjectShell
                | ExecutionOperation::CodeEvidence),
            ) = grant.operation
            {
                let project =
                    super::CodingProject::from_resources(&spec.definition.mandate.resources)
                        .ok_or_else(|| anyhow::anyhow!("coding project required"))?;
                let env: Stored<super::EnvironmentRecord> = self
                    .store
                    .require(&format!("environment/{}", binding.work_id))?;
                let (action, feature) = match op {
                    ExecutionOperation::ProjectWrite => {
                        (WorkAction::ModifyFiles, crate::features::WORKSPACE_WRITE)
                    }
                    ExecutionOperation::ProjectShell if project.shell => {
                        (WorkAction::ExecuteShell, crate::features::PROCESS_SHELL)
                    }
                    ExecutionOperation::ProjectRead => {
                        (WorkAction::Read, crate::features::WORKSPACE_READ)
                    }
                    ExecutionOperation::CodeEvidence => (
                        WorkAction::SaveArtifact,
                        crate::features::ORCHESTRATION_WORK,
                    ),
                    _ => anyhow::bail!("invalid coding grant"),
                };
                anyhow::ensure!(
                    env.value.work == binding.work_id
                        && env.value.repository == project.repository
                        && env.value.base == project.base
                        && input.environment_id.as_deref() == Some(&env.value.id)
                        && spec.definition.mandate.actions.contains(&action)
                        && grant.tool.feature.as_str() == feature
                        && spec
                            .definition
                            .mandate
                            .features
                            .contains_feature_id(feature),
                    "coding operation outside mandate"
                );
                continue;
            }
            anyhow::ensure!(
                !matches!(
                    grant.tool.feature.as_str(),
                    crate::features::ORCHESTRATION_DELEGATE
                        | crate::features::ORCHESTRATION_WORKFLOW
                        | crate::features::PROCESS_SHELL
                        | crate::features::WORKSPACE_WRITE
                ),
                "root work grant cannot start child execution or mutate the workspace"
            );
            if let Some(operation) = grant.operation {
                anyhow::ensure!(
                    grant.tool.feature.as_str() == crate::features::ORCHESTRATION_WORK
                        && grant.commands.is_none(),
                    "invalid work operation grant"
                );
                if operation == ExecutionOperation::SaveArtifact {
                    anyhow::ensure!(
                        spec.definition
                            .mandate
                            .actions
                            .contains(&WorkAction::SaveArtifact)
                            && spec
                                .definition
                                .mandate
                                .resources
                                .contains(&WorkResource::WorkArtifacts),
                        "artifact saving exceeds work mandate"
                    );
                }
            } else if grant.commands.is_none() {
                anyhow::ensure!(
                    spec.definition.mandate.actions.contains(&WorkAction::Read),
                    "work does not authorize reads"
                );
                anyhow::ensure!(
                    matches!(
                        grant.tool.effect.effect_class,
                        crate::runtime::graph::model::EffectClass::Pure
                            | crate::runtime::graph::model::EffectClass::ReadOnly
                    ),
                    "work tool needs an operation-level grant"
                );
            } else {
                for command in grant.commands.iter().flatten() {
                    let required = match command.as_str() {
                        "inspect" | "read" | "relations" | "recall" | "search_history"
                        | "history" | "find_type" | "list_types" | "find_action"
                        | "actions_for" => WorkAction::Read,
                        "save_note" | "save" | "relate" => WorkAction::SaveArtifact,
                        _ => anyhow::bail!("context operation is outside root work authority"),
                    };
                    anyhow::ensure!(
                        spec.definition.mandate.actions.contains(&required),
                        "context operation exceeds work mandate"
                    );
                }
            }
        }
        let scope = ExecutionScope::new(
            registry,
            &input,
            Arc::new(spec.definition.mandate.features.clone()),
            authority,
            tools,
        )?;
        let active = self.store.prepare_active_start(
            binding.work_id,
            &input.run.run_id,
            &spec.definition.mandate.budget,
        )?;
        let claimed = runs.begin_reserved(&input, active);
        let run = match claimed {
            Ok(ReservedStart::Started(run)) => run,
            Ok(ReservedStart::Existing(record)) => {
                anyhow::ensure!(record.work == input.run.work, "claimed run changed owner");
                return Ok(None);
            }
            Err(error) => {
                control.uncertain = Some(claim_operation);
                return Err(error);
            }
        };
        control.state = Some(state);
        Ok(Some(WorkExecutionStart {
            review: None,
            run,
            input,
            scope,
            started_at,
        }))
    }
}

fn validate(state: &WorkState, input: &ExecutionInput) -> WorkResult<()> {
    if state.binding() != input.run.work
        || state.active_run.as_deref() != Some(&input.run.run_id)
        || state.spec_revision != input.spec_revision
        || state.control_revision != input.control_revision
        || state.pause.is_some()
        || state.outcome.is_some()
        || !state.recovery.is_empty()
        || state.execution_sealed
        || state.stop_requested
    {
        return Err(WorkError::StaleExecution);
    }
    Ok(())
}

#[derive(Clone)]
struct WorkAuthority {
    engine: Arc<WorkEngine>,
    gate: Arc<Mutex<WorkControl>>,
    input: ExecutionInput,
    started_at: Instant,
    remaining_ms: Option<u64>,
}
impl WorkAuthority {
    fn id(&self) -> WorkId {
        self.input.run.work.expect("work binding").work_id
    }
    fn check(&self, control: &WorkControl) -> anyhow::Result<WorkSpec> {
        anyhow::ensure!(control.uncertain.is_none(), ExecutionStop::Revoked);
        if self
            .remaining_ms
            .is_some_and(|ms| self.started_at.elapsed().as_millis() >= ms as u128)
        {
            return Err(ExecutionStop::Budget.into());
        }
        let state = self.engine.store.work(self.id())?;
        validate(&state, &self.input).map_err(|_| ExecutionStop::Revoked)?;
        let round: Stored<ExecutionRound> = self
            .engine
            .store
            .require(&round_key(self.id(), &self.input.run.run_id))?;
        anyhow::ensure!(
            round.value.status == RoundStatus::Delivered && round.value.history.is_some(),
            "work input has not been durably delivered"
        );
        let spec = self.engine.store.spec(self.id(), state.spec_revision)?;
        Ok(spec)
    }
    fn delivered_operation(&self) -> OperationId {
        let hash =
            blake3::hash(format!("{}:work-input-delivered", self.input.run.run_id).as_bytes());
        OperationId(ulid::Ulid(u128::from_be_bytes(
            hash.as_bytes()[..16].try_into().expect("16 bytes"),
        )))
    }
}

impl crate::runtime::execution::WorkExecutionAuthority for WorkAuthority {
    fn create_child(
        &self,
        store: &crate::runtime::graph::GraphStore,
        run: crate::runtime::graph::GraphRun,
        plan: crate::runtime::graph::model::PlanRevision,
        event: crate::runtime::graph::model::RunEvent,
    ) -> anyhow::Result<crate::runtime::graph::journal::Stored<crate::runtime::graph::GraphRun>> {
        let control = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let spec = self.check(&control)?;
        let owner = run
            .work_owner
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("child missing work provenance"))?;
        anyhow::ensure!(
            store.belongs_to(&self.engine.runtime)
                && spec.definition.mandate.orchestration.contains(&owner.mode)
                && Some(owner.binding) == self.input.run.work
                && owner.root_run_id == self.input.run.run_id
                && owner.control_revision == self.input.control_revision
                && owner.spec_revision == self.input.spec_revision
                && owner.environment_id == self.input.environment_id,
            "child provenance mismatch"
        );
        if let Some(found) = store.get_run(&run.run_id)? {
            anyhow::ensure!(
                found.value.work_owner == run.work_owner,
                "conflicting child invocation"
            );
            return Ok(found);
        }
        let children = store.work_children(owner.binding.work_id, owner.binding.cycle_no)?;
        anyhow::ensure!(children.len() < 128, "work cycle child limit reached");
        anyhow::ensure!(
            !children.iter().any(|child| !matches!(
                child.status,
                crate::runtime::graph::GraphRunStatus::Failed
                    | crate::runtime::graph::GraphRunStatus::Completed
                    | crate::runtime::graph::GraphRunStatus::Cancelled
            )),
            "another child execution needs attention"
        );
        store.insert_run(run, plan, event)
    }
}

#[async_trait::async_trait]
impl ExecutionAuthority for WorkAuthority {
    fn stopped(&self) -> Option<ExecutionStop> {
        let control = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if control.uncertain.is_none()
            && control.state.as_ref().is_some_and(|s| {
                s.active_run.as_deref() == Some(&self.input.run.run_id) && s.execution_sealed
            })
        {
            return Some(ExecutionStop::Reported);
        }
        if control.uncertain.is_some()
            || control
                .state
                .as_ref()
                .is_some_and(|state| validate(state, &self.input).is_err())
        {
            Some(ExecutionStop::Revoked)
        } else if self
            .remaining_ms
            .is_some_and(|ms| self.started_at.elapsed().as_millis() >= ms as u128)
        {
            Some(ExecutionStop::Budget)
        } else {
            None
        }
    }
    async fn admit_model(&self, call: ModelCall) -> anyhow::Result<()> {
        let owner = self.clone();

        self.engine
            .blocking(move || owner.admit_model_sync(call))
            .await
    }
    async fn settle_model(&self, id: &str, usage: Option<TokenUsage>) -> anyhow::Result<()> {
        let owner = self.clone();
        let id = id.to_owned();
        self.engine
            .blocking(move || owner.settle_model_sync(&id, usage))
            .await
    }
    async fn admit_tool(&self) -> anyhow::Result<()> {
        let owner = self.clone();

        self.engine.blocking(move || owner.admit_tool_sync()).await
    }
    async fn inputs_delivered(&self, history: RecordPin) -> anyhow::Result<()> {
        let owner = self.clone();

        self.engine
            .blocking(move || owner.inputs_delivered_sync(history))
            .await
    }
    async fn finish_active(&self, elapsed_ms: u64) -> anyhow::Result<()> {
        let owner = self.clone();

        self.engine
            .blocking(move || owner.finish_active_sync(elapsed_ms))
            .await
    }
}

impl WorkAuthority {
    fn admit_model_sync(&self, call: ModelCall) -> anyhow::Result<()> {
        let mut control = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let spec = self.check(&control)?;
        anyhow::ensure!(
            call.run_id == self.input.run.run_id,
            "model call belongs to another run"
        );
        let context = self.engine.context.context(self.engine.access.clone())?;
        let sources = spec
            .sources()
            .into_iter()
            .chain(self.input.guard_sources())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let _sources = context
            .validate_current_guard(&sources, None, None)
            .map_err(|_| ExecutionStop::SourceUnavailable)?;
        let operation = super::usage::usage_operation(&self.input.run.run_id, &call.id);
        let result =
            self.engine
                .store
                .reserve_model(self.id(), call, &spec.definition.mandate.budget);
        if matches!(result, Err(WorkError::Storage(_))) {
            control.uncertain = Some(operation);
        }
        result.map_err(|error| match error {
            WorkError::BudgetExhausted => ExecutionStop::Budget.into(),
            WorkError::UsageUncertain => ExecutionStop::UsageUncertain.into(),
            other => other.into(),
        })
    }
    fn settle_model_sync(&self, id: &str, usage: Option<TokenUsage>) -> anyhow::Result<()> {
        let mut control = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let result = self
            .engine
            .store
            .settle_model(self.id(), id, &self.input.run.run_id, usage);
        let operation = super::usage::usage_operation(&self.input.run.run_id, id);
        if result.is_err() {
            control.uncertain = Some(operation);
        }
        if result.is_ok() && control.uncertain == Some(operation) {
            control.uncertain = None;
        }
        result.map_err(Into::into)
    }
    fn admit_tool_sync(&self) -> anyhow::Result<()> {
        let control = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let spec = self.check(&control)?;
        let context = self.engine.context.context(self.engine.access.clone())?;
        context
            .validate_current(
                &spec
                    .sources()
                    .into_iter()
                    .chain(self.input.guard_sources())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>(),
                None,
            )
            .map_err(|_| ExecutionStop::SourceUnavailable)?;
        Ok(())
    }
    fn inputs_delivered_sync(&self, history: RecordPin) -> anyhow::Result<()> {
        let mut control = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let id = self.id();
        let round: Stored<ExecutionRound> = self
            .engine
            .store
            .require(&round_key(id, &self.input.run.run_id))?;
        if round.value.history.as_ref() == Some(&history) {
            self.engine.store.state.confirm_durable()?;
            if control.uncertain == Some(self.delivered_operation()) {
                control.uncertain = None;
            }
            control.state = Some(self.engine.store.work(id)?);
            return Ok(());
        }
        let state = self.engine.store.work(id)?;
        let operation_id = self.delivered_operation();
        let result = self.engine.internal_locked(InternalCommand {
            operation_id,
            work_id: id,
            expected_revision: state.revision,
            action: InternalAction::DeliverInputs {
                binding: self.input.run.work.expect("binding"),
                run_id: self.input.run.run_id.clone(),
                history,
            },
        });
        self.engine
            .refresh_control(&mut control, operation_id, &result);
        result?;
        Ok(())
    }
    fn finish_active_sync(&self, elapsed_ms: u64) -> anyhow::Result<()> {
        let mut control = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let result = self
            .engine
            .store
            .finish_active(self.id(), &self.input.run.run_id, elapsed_ms);
        let operation = super::usage::active_operation(&self.input.run.run_id);
        if result.is_err() {
            control.uncertain = Some(operation);
        }
        if result.is_ok() && control.uncertain == Some(operation) {
            control.uncertain = None;
        }
        result.map_err(Into::into)
    }
}
