//! The owning execution boundary: work commands and actual dispatch admission
//! take the same short control lock. No lock is held while awaiting effects.
use super::{
    contracts::*,
    engine::{digest, now_ms},
    model::*,
    runtime::WorkRuntime,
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

impl WorkRuntime {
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
        work_id: WorkId,
        expected_revision: u64,
        operation_id: OperationId,
        action: InternalAction,
    ) -> WorkResult<ExecutionInput> {
        let InternalAction::ReserveRound {
            binding, run_id, ..
        } = &action
        else {
            return Err(WorkError::Invalid("expected a round reservation"));
        };
        let id = work_id;
        let gate = self.gate(id);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let op = operation_id;
        let hash = digest(&("execution_reservation", work_id, expected_revision, op, &action))?;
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
        let mut snapshot = self.snapshot(id, expected_revision)?;
        self.load_execution(&mut snapshot, &action)?;
        self.verify_execution_sources(&snapshot, &action)?;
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
                .database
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
        let mut continuation_sources: Vec<RecordPin> = match snapshot.state.current_continuation() {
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
        continuation_sources.extend(snapshot.spec.definition.related_artifacts.iter().cloned());
        let mut constraints = snapshot.spec.definition.constraints.clone();
        if let Some(plan) = &snapshot.spec.definition.personal_goal {
            constraints.push(plan.plan.clone());
        }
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
            authorization_source: snapshot.spec.authorization_source.clone(),
            goal: snapshot.spec.definition.goal.clone(),
            constraints,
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
        let change = transition::internal(&snapshot, &action, now_ms(), true)?;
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
        let context = self.database.context(self.access.clone())?;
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
            match grant.operation {
                Some(op @ (ExecutionOperation::Graph | ExecutionOperation::Delegate)) => {
                    let mode = if op == ExecutionOperation::Graph {
                        WorkOrchestration::Graph
                    } else {
                        WorkOrchestration::Delegate
                    };
                    anyhow::ensure!(
                        crate::work::contracts::orchestration_compiled(mode)
                            && spec.definition.mandate.orchestration.contains(&mode)
                            && grant.tool.feature.as_str() == mode.feature(),
                        "child execution outside work mandate"
                    );
                }
                Some(
                    op @ (ExecutionOperation::ProjectRead
                    | ExecutionOperation::ProjectWrite
                    | ExecutionOperation::ProjectShell
                    | ExecutionOperation::CodeEvidence),
                ) => {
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
                        ExecutionOperation::CodeEvidence => {
                            (WorkAction::SaveArtifact, crate::features::ORCHESTRATION_WORK)
                        }
                        _ => anyhow::bail!("invalid coding grant"),
                    };
                    anyhow::ensure!(
                        env.value.work == binding.work_id
                            && env.value.repository == project.repository
                            && env.value.base == project.base
                            && input.environment_id.as_deref() == Some(&env.value.id)
                            && spec.definition.mandate.actions.contains(&action)
                            && grant.tool.feature.as_str() == feature
                            && spec.definition.mandate.features.contains_feature_id(feature),
                        "coding operation outside mandate"
                    );
                }
                _ => {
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
                    if let Some(op) = grant.operation {
                        anyhow::ensure!(
                            grant.tool.feature.as_str() == crate::features::ORCHESTRATION_WORK
                                && grant.commands.is_none()
                                && (op != ExecutionOperation::SaveArtifact
                                    || (spec.definition.mandate.actions.contains(&WorkAction::SaveArtifact)
                                        && spec.definition.mandate.resources.contains(&WorkResource::WorkArtifacts))),
                            "invalid work operation grant"
                        );
                    } else if grant.commands.is_none() {
                        anyhow::ensure!(
                            spec.definition.mandate.actions.contains(&WorkAction::Read)
                                && matches!(
                                    grant.tool.effect.effect_class,
                                    crate::runtime::graph::model::EffectClass::Pure
                                        | crate::runtime::graph::model::EffectClass::ReadOnly
                                ),
                            "work tool exceeds read-only mandate"
                        );
                    } else {
                        for cmd in grant.commands.iter().flatten() {
                            let req = match cmd.as_str() {
                                "inspect" | "read" | "relations" | "recall" | "search_history"
                                | "history" | "find_type" | "list_types" | "find_action"
                                | "actions_for" => WorkAction::Read,
                                "save_note" | "save" | "relate" => WorkAction::SaveArtifact,
                                _ => anyhow::bail!("context operation is outside root work authority"),
                            };
                            anyhow::ensure!(
                                spec.definition.mandate.actions.contains(&req),
                                "context operation exceeds work mandate"
                            );
                        }
                    }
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
    engine: Arc<WorkRuntime>,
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
            .blocking(move || {
                let mut control = owner.gate.lock().unwrap_or_else(|e| e.into_inner());
                let spec = owner.check(&control)?;
                anyhow::ensure!(
                    call.run_id == owner.input.run.run_id,
                    "model call belongs to another run"
                );
                let context = owner.engine.database.context(owner.engine.access.clone())?;
                let sources = spec
                    .sources()
                    .into_iter()
                    .chain(owner.input.guard_sources())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>();
                let _sources = context
                    .validate_current_guard(&sources, None, None)
                    .map_err(|_| ExecutionStop::SourceUnavailable)?;
                let operation = super::usage::usage_operation(&owner.input.run.run_id, &call.id);
                let result = owner.engine.store.reserve_model(
                    owner.id(),
                    call,
                    &spec.definition.mandate.budget,
                );
                if matches!(result, Err(WorkError::Storage(_))) {
                    control.uncertain = Some(operation);
                }
                result.map_err(|error| match error {
                    WorkError::BudgetExhausted => ExecutionStop::Budget.into(),
                    WorkError::UsageUncertain => ExecutionStop::UsageUncertain.into(),
                    other => other.into(),
                })
            })
            .await
    }
    async fn settle_model(&self, id: &str, usage: Option<TokenUsage>) -> anyhow::Result<()> {
        let owner = self.clone();
        let id = id.to_owned();
        self.engine
            .blocking(move || {
                let mut control = owner.gate.lock().unwrap_or_else(|e| e.into_inner());
                let result =
                    owner
                        .engine
                        .store
                        .settle_model(owner.id(), &id, &owner.input.run.run_id, usage);
                let operation = super::usage::usage_operation(&owner.input.run.run_id, &id);
                if result.is_err() {
                    control.uncertain = Some(operation);
                } else if control.uncertain == Some(operation) {
                    control.uncertain = None;
                }
                result.map_err(Into::into)
            })
            .await
    }
    async fn admit_tool(&self) -> anyhow::Result<()> {
        let owner = self.clone();
        self.engine
            .blocking(move || {
                let control = owner.gate.lock().unwrap_or_else(|e| e.into_inner());
                let spec = owner.check(&control)?;
                let context = owner.engine.database.context(owner.engine.access.clone())?;
                context
                    .validate_current(
                        &spec
                            .sources()
                            .into_iter()
                            .chain(owner.input.guard_sources())
                            .collect::<std::collections::BTreeSet<_>>()
                            .into_iter()
                            .collect::<Vec<_>>(),
                        None,
                    )
                    .map_err(|_| ExecutionStop::SourceUnavailable)?;
                Ok(())
            })
            .await
    }
    async fn inputs_delivered(&self, history: RecordPin) -> anyhow::Result<()> {
        let owner = self.clone();
        self.engine
            .blocking(move || {
                let mut control = owner.gate.lock().unwrap_or_else(|e| e.into_inner());
                let id = owner.id();
                let round: Stored<ExecutionRound> = owner
                    .engine
                    .store
                    .require(&round_key(id, &owner.input.run.run_id))?;
                if round.value.history.as_ref() == Some(&history) {
                    owner.engine.store.state.confirm_durable()?;
                    if control.uncertain == Some(owner.delivered_operation()) {
                        control.uncertain = None;
                    }
                    control.state = Some(owner.engine.store.work(id)?);
                    return Ok(());
                }
                let state = owner.engine.store.work(id)?;
                let operation_id = owner.delivered_operation();
                let result = owner.engine.internal_locked(
                    id,
                    state.revision,
                    operation_id,
                    InternalAction::DeliverInputs {
                        binding: owner.input.run.work.expect("binding"),
                        run_id: owner.input.run.run_id.clone(),
                        history,
                    },
                );
                owner
                    .engine
                    .refresh_control(&mut control, operation_id, &result);
                result?;
                Ok(())
            })
            .await
    }
    async fn finish_active(&self, elapsed_ms: u64) -> anyhow::Result<()> {
        let owner = self.clone();
        self.engine
            .blocking(move || {
                let mut control = owner.gate.lock().unwrap_or_else(|e| e.into_inner());
                let result = owner.engine.store.finish_active(
                    owner.id(),
                    &owner.input.run.run_id,
                    elapsed_ms,
                );
                let operation = super::usage::active_operation(&owner.input.run.run_id);
                if result.is_err() {
                    control.uncertain = Some(operation);
                } else if control.uncertain == Some(operation) {
                    control.uncertain = None;
                }
                result.map_err(Into::into)
            })
            .await
    }
}
