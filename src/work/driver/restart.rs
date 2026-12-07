//! Recovery reads durable facts before opening work admission. A continuation
//! rotates the dispatch lease exactly once; the old session remains work-owned.
use super::*;
use crate::work::environment::ResolveCodingProject;
use crate::work::{
    model::{Assignment, ReportProposal},
    store::report_key,
    transition::report_sources,
};
impl WorkDriver {
    pub(super) fn validate_dispatch(&self, work: &WorkState, spec: &WorkSpec) -> WorkResult<()> {
        let mandate = &spec.definition.mandate;
        if let Some(host) = &self.runtime.host_features {
            mandate
                .features
                .ensure_attenuates(host)
                .map_err(|_| WorkError::Unauthorized)?;
        }
        super::super::usage::check_block(
            self.runtime
                .store
                .usage(work.work_id)?
                .blocked(&mandate.budget),
        )?;
        let ctx = self
            .runtime
            .database
            .context(self.runtime.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let mut sources = spec.sources();
        if let Some(g) = &work.personal_goal {
            if !g.can_reserve() {
                return Err(WorkError::Unauthorized);
            }
            sources.extend(g.review_source.iter().cloned());
        }
        ctx.validate_current(&sources.into_iter().collect::<Vec<_>>(), None)
            .map_err(WorkError::SourceUnavailable)?;
        let mut after = None;
        loop {
            let page: Page<WorkInput> = self.runtime.store.page(
                &format!("work/{}/input/", work.work_id),
                after.as_deref(),
                16,
            )?;
            let pins: Vec<_> = page
                .items
                .into_iter()
                .filter(|i| i.cycle_no == work.cycle_no && i.status == InputStatus::Pending)
                .map(|i| i.source)
                .collect();
            if !pins.is_empty() {
                ctx.validate_current(&pins, None)
                    .map_err(WorkError::SourceUnavailable)?;
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn recover_ready(&self, work: WorkState) -> WorkResult<()> {
        let id = work.work_id;
        let spec = self.runtime.store.spec(id, work.spec_revision)?;
        let result = self.reconcile_ready(&work, &spec);
        match result {
            Ok(None) => Ok(()),
            Ok(Some(reason)) => self.require_recovery(id, reason),
            Err(e) => self.require_recovery(id, start_failure(&e)?),
        }
    }

    fn reconcile_ready(
        &self,
        work: &WorkState,
        spec: &WorkSpec,
    ) -> WorkResult<Option<RecoveryReason>> {
        let id = work.work_id;
        self.validate_dispatch(work, spec)?;
        let graphs = crate::runtime::graph::GraphStore::new(self.runtime.runtime.clone())
            .work_children(id, work.cycle_no)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        if !graphs.is_empty() && !self.graph_recovered {
            return Ok(Some(RecoveryReason::CheckpointUnproven));
        }
        let env = self.runtime.environment(id)?;
        if let Some(project) = CodingProject::from_resources(&spec.definition.mandate.resources) {
            let mut resolved = project.clone();
            resolved
                .resolve(self.runtime.sandbox())
                .map_err(|e| WorkError::Rejected(e.to_string()))?;
            if &resolved != project {
                return Ok(Some(RecoveryReason::EnvironmentChanged));
            }
            if let Some(env) = &env {
                if env.repository != project.repository
                    || env.base != project.base
                    || env.work != id
                {
                    return Ok(Some(RecoveryReason::EnvironmentChanged));
                }
                env.ensure_ready()
                    .and_then(|()| env.check_confirmed())
                    .map_err(|e| WorkError::Rejected(e.to_string()))?;
            }
        }
        let Some(binding) = work.binding() else {
            return Ok(None);
        };
        let assignment = self
            .runtime
            .store
            .require::<Assignment>(&format!("work/{id}/assignment/{}", binding.assignment_id))?
            .value;
        if assignment.binding != binding
            || assignment.feature_digest != spec.definition.mandate.features.digest
            || assignment.environment_id != env.as_ref().map(|e| e.id.clone())
            || self
                .runs
                .work_session_owner(&assignment.session_id)
                .map_err(|e| WorkError::Corrupt(e.to_string()))?
                .is_some_and(|owner| owner != id)
        {
            return Ok(Some(RecoveryReason::EnvironmentChanged));
        }
        let Some(cp) = &work.continuation else {
            if !graphs.is_empty() {
                return Ok(Some(RecoveryReason::EnvironmentChanged));
            }
            if self.has_started_round(id, binding)? {
                return Ok(Some(RecoveryReason::CheckpointUnproven));
            }
            self.runtime.internal(
                id,
                work.revision,
                operation(&format!("recover-first/{id}/{}", binding.assignment_id)),
                InternalAction::Assign {
                    session_id: assignment.session_id,
                    environment_id: assignment.environment_id,
                    prior: Some(binding),
                },
            )?;
            return Ok(None);
        };
        if cp.spec_revision != work.spec_revision
            || cp.control_revision != work.control_revision
            || cp.recovered.unwrap_or(cp.binding) != binding
        {
            return Ok(Some(RecoveryReason::CheckpointUnproven));
        }
        if self
            .runs
            .work_session_owner(&assignment.session_id)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?
            != Some(id)
        {
            return Ok(Some(RecoveryReason::EnvironmentChanged));
        }
        let round = self
            .runtime
            .store
            .require::<ExecutionRound>(&round_key(id, &cp.run_id))?
            .value;
        if let Some(child) = &cp.child {
            if !matches!(
                round.status,
                RoundStatus::Settled {
                    outcome: RoundOutcome::Interrupted,
                    report_applied: false
                }
            ) || round.binding != cp.binding
                || round.control_revision != cp.control_revision
                || round.spec_revision != cp.spec_revision
                || !self.safe_child(work, &round, child)?
            {
                return Ok(Some(RecoveryReason::CheckpointUnproven));
            }
        } else {
            let report = self
                .runtime
                .store
                .require::<ReportProposal>(&report_key(id, &cp.run_id))?
                .value;
            if round.binding != cp.binding
                || round.spec_revision != cp.spec_revision
                || round.control_revision != cp.control_revision
                || !matches!(
                    round.status,
                    RoundStatus::Settled {
                        outcome: RoundOutcome::Succeeded,
                        report_applied: true
                    }
                )
                || report.binding != cp.binding
                || report.run_id != cp.run_id
                || !matches!(&report.draft.next, ReportNext::Continue { next_action } if next_action == &cp.next_action)
            {
                return Err(WorkError::Corrupt(
                    "continuation does not match its settled report".into(),
                ));
            }
            let ctx = self
                .runtime
                .database
                .context(self.runtime.access.clone())
                .map_err(WorkError::SourceUnavailable)?;
            ctx.validate_current(
                &report_sources(&report.draft)
                    .into_iter()
                    .collect::<Vec<_>>(),
                None,
            )
            .map_err(WorkError::SourceUnavailable)?;
            // A model instruction alone cannot prevent replay of a shell or edit.
            // Until the next action has a machine-verifiable effect identity, hold
            // any cycle with a prior external write for explicit reconciliation.
            if !self.no_prior_external_write(work, None)? {
                return Ok(Some(RecoveryReason::CheckpointUnproven));
            }
        }
        if cp.recovered.is_none() {
            self.runtime.internal(
                id,
                work.revision,
                operation(&format!(
                    "recover-checkpoint/{id}/{}/{}",
                    work.cycle_no, cp.run_id
                )),
                InternalAction::Assign {
                    session_id: assignment.session_id,
                    environment_id: assignment.environment_id,
                    prior: Some(binding),
                },
            )?;
        }
        Ok(None)
    }

    fn has_started_round(&self, id: WorkId, binding: miumiu_core::WorkBinding) -> WorkResult<bool> {
        let mut after = None;
        loop {
            let page: Page<ExecutionRound> =
                self.runtime
                    .store
                    .page(&format!("work/{id}/round/"), after.as_deref(), 16)?;
            if page
                .items
                .iter()
                .any(|r| r.binding == binding && (r.history.is_some() || r.report_submitted))
            {
                return Ok(true);
            }
            after = page.next;
            if after.is_none() {
                return Ok(false);
            }
        }
    }

    pub(super) fn retire_unclaimed(&self, work: &WorkState) -> WorkResult<bool> {
        if work.stop_requested
            || work.outcome.is_some()
            || work.pause.is_some()
            || !work.recovery.is_empty()
            || (work.assignment.is_none() && work.current_continuation().is_none())
        {
            return Ok(false);
        }
        let Some(id) = work.active_run.as_ref() else {
            return Ok(false);
        };
        let input = self
            .runs
            .reserved_input(id)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        if input.run.work != work.binding()
            || input.control_revision != work.control_revision
            || input.spec_revision != work.spec_revision
            || !self
                .runs
                .get_run(id)
                .map_err(|e| WorkError::Corrupt(e.to_string()))?
                .is_some_and(|r| r.status == RunStatus::Interrupted)
            || self
                .runs
                .work_claimed(&input)
                .map_err(|e| WorkError::Corrupt(e.to_string()))?
        {
            return Ok(false);
        }
        self.runtime.internal(
            work.work_id,
            work.revision,
            operation(&format!("retire-unclaimed/{id}")),
            InternalAction::FinishRound {
                binding: input.run.work.unwrap(),
                run_id: id.clone(),
                outcome: RoundOutcome::Interrupted,
                parked_child: None,
                unclaimed: true,
            },
        )?;
        Ok(true)
    }

    // Graph recovery ran first. The root invocation may lack its final receipt
    // only when its exact child holds the durable next step and all other
    // effects have known outcomes. Never infer an effect from changed bytes.
    pub(super) fn park_safe_child(&self, work: &WorkState) -> WorkResult<bool> {
        if !self.graph_recovered
            || work.pause.is_some()
            || work.stop_requested
            || work.attention.is_some()
            || work.outcome.is_some()
            || !work.recovery.is_empty()
            || work.current_delivery.is_some()
        {
            return Ok(false);
        }
        let Some(run) = work.active_run.as_deref() else {
            return Ok(false);
        };
        if !self
            .runs
            .get_run(run)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?
            .is_some_and(|r| r.status == RunStatus::Interrupted)
            || self
                .runtime
                .store
                .get::<ReportProposal>(&report_key(work.work_id, run))?
                .is_some()
        {
            return Ok(false);
        }
        let round = self
            .runtime
            .store
            .require::<ExecutionRound>(&round_key(work.work_id, run))?
            .value;
        if work.binding() != Some(round.binding)
            || work.spec_revision != round.spec_revision
            || work.control_revision != round.control_revision
        {
            return Ok(false);
        }
        let store = crate::runtime::graph::GraphStore::new(self.runtime.runtime.clone());
        let children = store
            .work_children(work.work_id, work.cycle_no)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        let mut candidates = children
            .iter()
            .filter(|g| g.work_owner.as_ref().is_some_and(|o| o.root_run_id == run));
        let Some(graph) = candidates.next() else {
            return Ok(false);
        };
        if candidates.next().is_some() {
            return Ok(false);
        }
        let child = crate::work::model::ChildCheckpoint {
            id: graph.run_id.clone(),
            invocation: graph.work_owner.as_ref().unwrap().invocation_id.clone(),
            plan_revision: graph.active_plan_revision,
        };
        if !self.safe_child(work, &round, &child)? {
            return Ok(false);
        }
        self.runtime.internal(
            work.work_id,
            work.revision,
            operation(&format!("park-child/{run}")),
            InternalAction::FinishRound {
                binding: round.binding,
                run_id: run.into(),
                outcome: RoundOutcome::Interrupted,
                parked_child: Some(child),
                unclaimed: false,
            },
        )?;
        Ok(true)
    }

    fn safe_child(
        &self,
        work: &WorkState,
        round: &ExecutionRound,
        child: &crate::work::model::ChildCheckpoint,
    ) -> WorkResult<bool> {
        use crate::runtime::graph::{
            model::{EffectReceiptStatus as Effect, GraphRunStatus as Status},
            GraphStore,
        };
        let store = GraphStore::new(self.runtime.runtime.clone());
        let graph = store
            .get_run(&child.id)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?
            .ok_or_else(|| WorkError::Corrupt("missing recovery child".into()))?
            .value;
        if !matches!(graph.status, Status::Running | Status::Planned)
            || graph.running_node_id.is_some()
            || graph.suspension.is_some()
            || graph.ready_node_ids.is_empty()
            || graph.active_plan_revision != child.plan_revision
            || !graph.work_owner.is_some_and(|o| {
                o.binding == round.binding
                    && o.root_run_id == round.run_id
                    && o.invocation_id == child.invocation
                    && o.spec_revision == round.spec_revision
                    && o.control_revision == round.control_revision
            })
            || store
                .list_effects(&child.id)
                .map_err(|e| WorkError::Corrupt(e.to_string()))?
                .iter()
                .any(|e| !matches!(e.value.status, Effect::Committed | Effect::NotCommitted))
        {
            return Ok(false);
        }
        self.no_prior_external_write(work, Some((&round.run_id, &child.invocation)))
    }

    fn no_prior_external_write(
        &self,
        work: &WorkState,
        child: Option<(&str, &str)>,
    ) -> WorkResult<bool> {
        let graphs = crate::runtime::graph::GraphStore::new(self.runtime.runtime.clone());
        let children = graphs
            .work_children(work.work_id, work.cycle_no)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        let mut after = None;
        loop {
            let page: Page<ExecutionRound> = self.runtime.store.page(
                &format!("work/{}/round/", work.work_id),
                after.as_deref(),
                16,
            )?;
            for round in page
                .items
                .into_iter()
                .filter(|r| r.binding.cycle_no == work.cycle_no)
            {
                let mut cursor = None;
                loop {
                    let (calls, next) = self
                        .runs
                        .tool_receipts(&round.run_id, cursor.as_deref())
                        .map_err(|e| WorkError::Corrupt(e.to_string()))?;
                    for call in calls {
                        use crate::tools::types::{ToolOutcome, WorkToolRole};
                        if call.role == WorkToolRole::ChildExecution
                            && child == Some((round.run_id.as_str(), call.id.as_str()))
                        {
                            continue;
                        }
                        if !call.terminal
                            || matches!(call.outcome, None | Some(ToolOutcome::EffectUnknown))
                        {
                            return Ok(false);
                        }
                        if matches!(
                            call.outcome,
                            Some(ToolOutcome::FailedNoEffect | ToolOutcome::RejectedBeforeDispatch)
                        ) {
                            continue;
                        }
                        if call.role == WorkToolRole::ChildExecution {
                            use crate::runtime::graph::model::{
                                EffectReceiptStatus as Effect, GraphRunStatus,
                            };
                            let Some(g) = children.iter().find(|g| {
                                g.work_owner.as_ref().is_some_and(|o| {
                                    o.root_run_id == round.run_id
                                        && o.invocation_id == call.id
                                        && o.binding == round.binding
                                })
                            }) else {
                                return Ok(false);
                            };
                            let owner = g.work_owner.as_ref().unwrap();
                            if g.status != GraphRunStatus::Completed
                                || !owner.tools.iter().all(|t| match &owner.tool_roles {
                                    Some(roles) => roles.get(t) == Some(&WorkToolRole::Source),
                                    None => WorkToolRole::legacy(t) == WorkToolRole::Source,
                                })
                                || graphs
                                    .list_effects(&g.run_id)
                                    .map_err(|e| WorkError::Corrupt(e.to_string()))?
                                    .iter()
                                    .any(|e| {
                                        !matches!(
                                            e.value.status,
                                            Effect::Committed | Effect::NotCommitted
                                        )
                                    })
                            {
                                return Ok(false);
                            }
                        } else if !matches!(call.role, WorkToolRole::Source | WorkToolRole::Local) {
                            // New mutators must supply a durable replay rule before auto-recovery.
                            return Ok(false);
                        }
                    }
                    cursor = next;
                    if cursor.is_none() {
                        break;
                    }
                }
            }
            after = page.next;
            if after.is_none() {
                return Ok(true);
            }
        }
    }
}
