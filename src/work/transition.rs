//! Domain decisions only. I/O and locking belong to the engine/store.
use super::{contracts::*, model::*};
use miumiu_core::{AssignmentId, WorkId};
use mmdb::context::RecordPin;
use std::collections::BTreeSet;

pub(crate) fn create(request: &CreateWork, user: &UserAuthority, now: u64) -> WorkResult<Change> {
    validate_spec(&request.spec, user)?;
    let id = WorkId::new();
    let spec = WorkSpec {
        revision: 1,
        definition: request.spec.clone(),
        authorization_source: user.source.clone(),
    };
    let state = WorkState {
        personal_goal: spec
            .definition
            .personal_goal
            .as_ref()
            .map(|g| super::GoalState::pending(g, None)),
        schema_version: SCHEMA_VERSION,
        conditional_restart: true,
        continuation: None,
        queue_cursor: 0,
        queue_sort_group: 0,
        first_dispatch: None,
        work_id: id,
        revision: 1,
        cycle_no: 1,
        spec_revision: 1,
        control_revision: 1,
        assignment_generation: 0,
        assignment: None,
        active_run: None,
        execution_sealed: false,
        stop_requested: false,
        pause: None,
        outcome: None,
        recovery: BTreeSet::new(),
        input_sequence: 0,
        pending_inputs: 0,
        attention_sequence: 0,
        attention: None,
        delivery_sequence: 0,
        current_delivery: None,
        ready: true,
        answer_priority: false,
        resume_interrupted: false,
        continue_after_round: None,
        last_progress: None,
        related_work: request.related_work,
        origin: user.source.clone(),
        created_at_ms: now,
        updated_at_ms: now,
    };
    let mut change = Change::new(state, WorkEventKind::Created, Some(user.source.clone()));
    change.required_sources.extend(spec.sources());
    change.records.push(RecordChange::Spec(spec));
    change.records.push(RecordChange::Cycle(Stored {
        revision: 0,
        value: WorkCycle {
            number: 1,
            initial_spec_revision: 1,
            started_at_ms: now,
            outcome: None,
            acceptance: None,
        },
    }));
    append_input(&mut change, user.source.clone(), InputPurpose::Instruction)?;
    Ok(change)
}

pub(crate) fn user(
    snapshot: &Snapshot,
    action: &UserAction,
    user: &UserAuthority,
    now: u64,
) -> WorkResult<Change> {
    if let UserAction::FollowUp {
        spec,
        purpose,
        resume,
        answer,
    } = action
    {
        if matches!(snapshot.state.outcome, Some(CycleOutcome::Completed { .. })) {
            if !resume {
                return Err(WorkError::Blocked(
                    "completed work needs an explicit request to continue or revise",
                ));
            }
            if answer.is_some() {
                return Err(WorkError::Invalid("completed work has no pending answer"));
            }
            return self::user(
                snapshot,
                &UserAction::Reopen { spec: spec.clone() },
                user,
                now,
            );
        }
        require_open(&snapshot.state)?;
        if spec.is_some() && answer.is_some() {
            return Err(WorkError::Invalid(
                "revise the question's specification or answer its old version, not both",
            ));
        }
        let base = if let Some(spec) = spec {
            UserAction::Revise { spec: spec.clone() }
        } else if let Some(answer) = answer {
            UserAction::Answer {
                attention: answer.attention,
                expected_attention_revision: answer.revision,
            }
        } else {
            UserAction::AppendInput {
                source: user.source.clone(),
                purpose: *purpose,
            }
        };
        let mut change = self::user(snapshot, &base, user, now)?;
        if *resume {
            resume_work(&mut change, snapshot)?;
            if let Some(run_id) = &change.state.active_run {
                if change.state.stop_requested {
                    change.state.continue_after_round = Some(ContinueAfterRound {
                        run_id: run_id.clone(),
                        control_revision: change.state.control_revision,
                        source: user.source.clone(),
                    });
                }
            } else {
                retry_settled_work(&mut change, snapshot)?;
            }
        }
        return Ok(change);
    }
    let mut change = start(
        snapshot,
        WorkEventKind::InputReceived,
        Some(user.source.clone()),
        now,
    )?;
    if !matches!(
        action,
        UserAction::ReconcileChild { .. }
            | UserAction::Reopen { .. }
            | UserAction::ArchiveEnvironment
            | UserAction::CleanEnvironment
    ) {
        require_open(&change.state)?;
    }
    match action {
        UserAction::ReviewPlan { approved } => {
            snapshot
                .spec
                .definition
                .mandate
                .features
                .ensure_attenuates(&user.features)
                .map_err(|_| WorkError::Unauthorized)?;
            let goal = change
                .state
                .personal_goal
                .as_mut()
                .ok_or(WorkError::Invalid("work has no personal plan"))?;
            goal.review = if *approved {
                super::PlanReview::Approved
            } else {
                super::PlanReview::ChangesRequested
            };
            goal.review_source = Some(user.source.clone());
            goal.eligible_since_ms = now;
            change.required_sources.extend(snapshot.spec.sources());
            change.event = WorkEventKind::PlanReviewed;
            if !approved {
                request_stop(&mut change)?;
            }
        }
        UserAction::DeliverScheduled {
            due_ms,
            observed_at_ms,
            running_since_ms,
        } => {
            if change.state.scheduled_at() != Some(*due_ms) || *observed_at_ms > now {
                return Err(WorkError::Blocked(
                    "scheduled occurrence is no longer authorized",
                ));
            }
            let plan = snapshot
                .spec
                .definition
                .personal_goal
                .as_ref()
                .ok_or(WorkError::Invalid("missing plan"))?;
            let schedule = plan
                .schedule
                .as_ref()
                .ok_or(WorkError::Invalid("missing schedule"))?;
            let goal = change
                .state
                .personal_goal
                .as_mut()
                .ok_or(WorkError::Invalid("missing goal"))?;
            if goal.review_source.as_ref() != Some(&user.source) {
                return Err(WorkError::Unauthorized);
            }
            snapshot
                .spec
                .definition
                .mandate
                .features
                .ensure_attenuates(&user.features)
                .map_err(|_| WorkError::Unauthorized)?;
            let (occurrence, next, deliver) = schedule.occurrence(
                *due_ms,
                *observed_at_ms,
                goal.eligible_since_ms.max(*running_since_ms),
            )?;
            goal.last_trigger_ms = Some(occurrence);
            goal.next_trigger_ms = next;
            change.required_sources.extend(snapshot.spec.sources());
            if deliver {
                goal.waiting_for_trigger = false;
                append_input(&mut change, plan.plan.clone(), InputPurpose::Material)?;
                change.event = WorkEventKind::ScheduledInput;
            } else {
                change.event = WorkEventKind::ScheduledOccurrenceSkipped;
            }
        }
        UserAction::ReconcileChild { child, .. } => {
            if snapshot.state.active_run.is_some() {
                return Err(WorkError::Blocked("wait for the root round to settle"));
            }
            change.event = WorkEventKind::RecoveryResolved;
            if let Some(attention) = snapshot.attention.as_ref() {
                if attention.value.child.as_ref() == Some(child) {
                    supersede_attention(snapshot, &mut change)?;
                }
            }
        }
        UserAction::ArchiveEnvironment | UserAction::CleanEnvironment => {
            if snapshot.state.outcome.is_none()
                || snapshot.state.active_run.is_some()
                || !snapshot.state.recovery.is_empty()
                || super::CodingProject::from_resources(&snapshot.spec.definition.mandate.resources)
                    .is_none()
            {
                return Err(WorkError::Blocked("environment still in use or unresolved"));
            }
            change.event = if matches!(action, UserAction::CleanEnvironment) {
                WorkEventKind::EnvironmentCleaned
            } else {
                WorkEventKind::EnvironmentArchived
            };
        }
        UserAction::FollowUp { .. } => unreachable!("handled above"),
        UserAction::AppendInput { source, purpose } => {
            if *purpose == InputPurpose::Answer
                || (*purpose == InputPurpose::Instruction && *source != user.source)
            {
                return Err(WorkError::Unauthorized);
            }
            append_input(&mut change, source.clone(), *purpose)?;
        }
        UserAction::Revise { spec } => {
            validate_spec(spec, user)?;
            change.event = WorkEventKind::SpecRevised;
            replace_spec(&mut change, spec, &snapshot.spec, user)?;
            supersede_attention(snapshot, &mut change)?;
            append_input(&mut change, user.source.clone(), InputPurpose::Instruction)?;
            request_stop(&mut change)?;
        }
        UserAction::Pause => {
            change.event = WorkEventKind::Paused;
            change.state.pause = Some(ControlFact {
                source: user.source.clone(),
                at_ms: now,
            });
            request_stop(&mut change)?;
        }
        UserAction::Resume => {
            change.event = WorkEventKind::Resumed;
            resume_work(&mut change, snapshot)?;
        }
        UserAction::Cancel => {
            change.event = WorkEventKind::Cancelled;
            let outcome = CycleOutcome::Cancelled {
                source: user.source.clone(),
                at_ms: now,
            };
            change.state.outcome = Some(outcome.clone());
            change.state.ready = false;
            change.state.current_delivery = None;
            supersede_attention(snapshot, &mut change)?;
            let mut cycle = snapshot.cycle.clone();
            cycle.value.outcome = Some(outcome);
            change.records.push(RecordChange::Cycle(cycle));
            request_stop(&mut change)?;
        }
        UserAction::Answer {
            attention,
            expected_attention_revision,
        } => {
            let mut pending = snapshot.attention.clone().ok_or(WorkError::NotFound)?;
            if pending.value.id != *attention
                || pending.value.revision != *expected_attention_revision
            {
                return Err(WorkError::Invalid(
                    "answer does not name the current question version",
                ));
            }
            if pending.value.cycle_no != change.state.cycle_no
                || pending.value.spec_revision != change.state.spec_revision
                || pending.value.status != AttentionStatus::Pending
            {
                return Err(WorkError::Invalid("question is no longer pending"));
            }
            change.event = WorkEventKind::AnswerReceived;
            change.state.answer_priority = true;
            append_input(&mut change, user.source.clone(), InputPurpose::Answer)?;
            pending.value.revision = next(pending.value.revision)?;
            pending.value.status = AttentionStatus::Answered {
                source: user.source.clone(),
                input_sequence: change.state.input_sequence,
            };
            change.state.attention = None;
            change.records.push(RecordChange::Attention(pending));
        }
        UserAction::Accept {
            cycle_no,
            spec_revision,
            delivery_version,
        } => {
            if *cycle_no != change.state.cycle_no
                || *spec_revision != change.state.spec_revision
                || change.state.current_delivery != Some(*delivery_version)
            {
                return Err(WorkError::Invalid(
                    "acceptance does not name the current delivery",
                ));
            }
            if change.state.phase() != WorkPhase::Reviewable || change.state.pending_inputs != 0 {
                return Err(WorkError::Blocked("delivery is not ready for acceptance"));
            }
            let delivery = snapshot.delivery.as_ref().ok_or(WorkError::NotFound)?;
            if delivery.cycle_no != *cycle_no
                || delivery.spec_revision != *spec_revision
                || delivery.version != *delivery_version
            {
                return Err(WorkError::Invalid("delivery binding is stale"));
            }
            change.event = WorkEventKind::Accepted;
            change.required_sources.extend(snapshot.spec.sources());
            change.required_sources.extend(delivery.sources());
            complete(
                &mut change,
                snapshot.cycle.clone(),
                *delivery_version,
                CompletionPolicy::HumanReview,
                Some(user.source.clone()),
            );
        }
        UserAction::Reopen { spec } => {
            if !matches!(change.state.outcome, Some(CycleOutcome::Completed { .. }))
                || change.state.active_run.is_some()
            {
                return Err(WorkError::Blocked("only a completed work can be reopened"));
            }
            change.event = WorkEventKind::Reopened;
            change.state.cycle_no = next(change.state.cycle_no)?;
            change.state.control_revision = next(change.state.control_revision)?;
            change.state.assignment = None;
            change.state.conditional_restart = true;
            change.state.first_dispatch = None;
            change.state.continuation = None;
            change.state.outcome = None;
            change.state.pause = None;
            if change
                .state
                .recovery
                .contains(&RecoveryReason::AwaitingResume)
                && change.state.resume_interrupted
            {
                change.state.recovery.remove(&RecoveryReason::Interrupted);
            }
            change.state.resume_interrupted = false;
            change.state.recovery.clear();
            change.state.continue_after_round = None;
            change.state.current_delivery = None;
            change.state.execution_sealed = false;
            change.state.stop_requested = false;
            change.state.last_progress = None;
            if let Some(plan) = &snapshot.spec.definition.personal_goal {
                change.state.personal_goal = Some(super::GoalState::pending(
                    plan,
                    change.state.personal_goal.as_ref(),
                ));
            }
            if let Some(spec) = spec {
                validate_spec(spec, user)?;
                replace_spec(&mut change, spec, &snapshot.spec, user)?;
            } else {
                // Completion and control are renewed; the agreed mandate and
                // budget are retained when no replacement was requested.
                snapshot
                    .spec
                    .definition
                    .mandate
                    .features
                    .ensure_attenuates(&user.features)
                    .map_err(|_| WorkError::Unauthorized)?;
                change.required_sources.extend(snapshot.spec.sources());
            }
            change.records.push(RecordChange::Cycle(Stored {
                revision: 0,
                value: WorkCycle {
                    number: change.state.cycle_no,
                    initial_spec_revision: change.state.spec_revision,
                    started_at_ms: now,
                    outcome: None,
                    acceptance: None,
                },
            }));
            append_input(&mut change, user.source.clone(), InputPurpose::Instruction)?;
        }
        UserAction::Retry => {
            change.event = WorkEventKind::RetryRequested;
            retry_settled_work(&mut change, snapshot)?;
        }
    }
    Ok(change)
}

fn retry_settled_work(change: &mut Change, snapshot: &Snapshot) -> WorkResult<()> {
    if change.state.active_run.is_some() {
        return Err(WorkError::Blocked("the previous round has not settled"));
    }
    change.state.recovery.retain(|reason| {
        !matches!(
            reason,
            RecoveryReason::Interrupted
                | RecoveryReason::MissingReport
                | RecoveryReason::NoProgress
        )
    });
    change.required_sources.extend(snapshot.spec.sources());
    change.state.ready = true;
    Ok(())
}

fn resume_work(change: &mut Change, snapshot: &Snapshot) -> WorkResult<()> {
    if change.state.pause.is_some() || !change.state.recovery.is_empty() {
        if let Some(goal) = &mut change.state.personal_goal {
            goal.eligible_since_ms = change.state.updated_at_ms;
        }
    }
    change.state.pause = None;
    change
        .state
        .recovery
        .remove(&RecoveryReason::CheckpointUnproven);
    change
        .state
        .recovery
        .remove(&RecoveryReason::AuthorityChanged);
    if change
        .state
        .recovery
        .contains(&RecoveryReason::AwaitingResume)
        && change.state.resume_interrupted
    {
        change.state.recovery.remove(&RecoveryReason::Interrupted);
    }
    change.state.resume_interrupted = false;
    change
        .state
        .recovery
        .remove(&RecoveryReason::AwaitingResume);
    change.state.control_revision = next(change.state.control_revision)?;
    change.required_sources.extend(snapshot.spec.sources());
    Ok(())
}

pub(crate) fn internal(
    snapshot: &Snapshot,
    action: &InternalAction,
    now: u64,
    sources_current: bool,
) -> WorkResult<Change> {
    if let InternalAction::RetireUnclaimed { binding, run_id } = action {
        let state = &snapshot.state;
        let round = checked_round(snapshot, binding, run_id)?;
        if !state.conditional_restart
            || state.active_run.as_deref() != Some(run_id)
            || state.binding() != Some(*binding)
            || state.spec_revision != round.value.spec_revision
            || state.control_revision != round.value.control_revision
            || state.pause.is_some()
            || state.stop_requested
            || !state.recovery.is_empty()
            || state.outcome.is_some()
            || !matches!(round.value.status, RoundStatus::Reserved)
            || snapshot.report.is_some()
            || round.value.history.is_some()
            || (state.first_dispatch.is_none() && state.current_continuation().is_none())
        {
            return Err(WorkError::StaleExecution);
        }
        let mut change = super::settlement::finish(
            snapshot,
            binding,
            run_id,
            RoundOutcome::Interrupted,
            now,
            sources_current,
        )?;
        change.state.recovery.remove(&RecoveryReason::Interrupted);
        change.state.first_dispatch = state.first_dispatch.clone();
        change.state.continuation = state.continuation.clone();
        return Ok(change);
    }
    if let InternalAction::ParkRecoveredChild {
        binding,
        run_id,
        child,
    } = action
    {
        let state = &snapshot.state;
        let round = checked_round(snapshot, binding, run_id)?;
        if !state.conditional_restart
            || state.active_run.as_deref() != Some(run_id)
            || state.binding() != Some(*binding)
            || state.spec_revision != round.value.spec_revision
            || state.control_revision != round.value.control_revision
            || state.pause.is_some()
            || state.outcome.is_some()
            || !state.recovery.is_empty()
            || state.stop_requested
            || state.current_delivery.is_some()
            || state.attention.is_some()
            || snapshot.report.is_some()
        {
            return Err(WorkError::StaleExecution);
        }
        let mut change = super::settlement::finish(
            snapshot,
            binding,
            run_id,
            RoundOutcome::Interrupted,
            now,
            sources_current,
        )?;
        change.state.recovery.remove(&RecoveryReason::Interrupted);
        change.state.continuation = Some(Continuation {
            run_id: run_id.clone(),
            binding: *binding,
            control_revision: state.control_revision,
            spec_revision: state.spec_revision,
            next_action: snapshot.spec.definition.goal.clone(),
            child: Some(child.clone()),
            recovered: None,
        });
        return Ok(change);
    }
    if let InternalAction::FinishRound {
        binding,
        run_id,
        outcome,
    } = action
    {
        return super::settlement::finish(
            snapshot,
            binding,
            run_id,
            *outcome,
            now,
            sources_current,
        );
    }
    let mut change = start(snapshot, WorkEventKind::Assigned, None, now)?;
    change.execution_binding = match action {
        InternalAction::ReserveRound { binding, .. }
        | InternalAction::DeliverInputs { binding, .. }
        | InternalAction::Report { binding, .. } => Some(*binding),
        _ => None,
    };
    match action {
        InternalAction::RecoverContinuation {
            prior,
            run_id,
            next_action,
            session_id,
            environment_id,
        } => {
            let state = &mut change.state;
            let cp = state
                .continuation
                .as_ref()
                .ok_or(WorkError::StaleExecution)?;
            if !state.can_run()
                || !state.conditional_restart
                || cp.recovered.is_some()
                || state.binding() != Some(*prior)
                || cp.binding != *prior
                || cp.run_id != *run_id
                || cp.next_action != *next_action
                || cp.spec_revision != state.spec_revision
                || cp.control_revision != state.control_revision
            {
                return Err(WorkError::StaleExecution);
            }
            state.assignment_generation = next(state.assignment_generation)?;
            state.assignment = Some(AssignmentId::new());
            let binding = state.binding().expect("new assignment");
            state.continuation.as_mut().unwrap().recovered = Some(binding);
            change.records.push(RecordChange::Assignment(Assignment {
                binding,
                session_id: session_id.clone(),
                environment_id: environment_id.clone(),
                feature_digest: snapshot.spec.definition.mandate.features.digest.clone(),
            }));
            change.event = WorkEventKind::ContinuationRecovered;
            change.run_id = Some(run_id.clone());
            change.source = Some(next_action.clone());
            change.required_sources.extend(snapshot.spec.sources());
            change.required_sources.insert(next_action.clone());
        }
        InternalAction::RecoverUnstarted {
            prior,
            session_id,
            environment_id,
        } => {
            if !change.state.can_run()
                || !change.state.conditional_restart
                || change.state.binding() != Some(*prior)
                || !matches!(change.state.first_dispatch, Some(FirstDispatch::Assigned))
            {
                return Err(WorkError::StaleExecution);
            }
            change.state.assignment_generation = next(change.state.assignment_generation)?;
            change.state.assignment = Some(AssignmentId::new());
            change.state.first_dispatch = Some(FirstDispatch::Recovered);
            change.records.push(RecordChange::Assignment(Assignment {
                binding: change.state.binding().unwrap(),
                session_id: session_id.clone(),
                environment_id: environment_id.clone(),
                feature_digest: snapshot.spec.definition.mandate.features.digest.clone(),
            }));
            change.event = WorkEventKind::ContinuationRecovered;
            change.required_sources.extend(snapshot.spec.sources());
        }
        InternalAction::Assign {
            session_id,
            environment_id,
        } => {
            require_open(&change.state)?;
            if !change.state.can_run() {
                return Err(WorkError::Blocked("work is not ready to assign"));
            }
            if change.state.conditional_restart {
                change.state.first_dispatch = Some(FirstDispatch::Assigned);
            }
            valid_identity(session_id)?;
            if let Some(environment) = environment_id {
                valid_identity(environment)?;
            }
            change.state.assignment_generation = next(change.state.assignment_generation)?;
            change.state.assignment = Some(AssignmentId::new());
            change.records.push(RecordChange::Assignment(Assignment {
                binding: change.state.binding().expect("assignment was created"),
                session_id: session_id.clone(),
                environment_id: environment_id.clone(),
                feature_digest: snapshot.spec.definition.mandate.features.digest.clone(),
            }));
            change.required_sources.extend(snapshot.spec.sources());
        }
        InternalAction::ReserveRound {
            binding,
            run_id,
            inputs,
        } => {
            require_open(&change.state)?;
            if change.state.binding().as_ref() != Some(binding) {
                return Err(WorkError::StaleExecution);
            }
            if !change.state.can_run() {
                return Err(WorkError::Blocked("work is not ready to execute"));
            }
            if let Some(goal) = &mut change.state.personal_goal {
                goal.rounds_used = next(goal.rounds_used)?;
                if let Some(grant) = &goal.review_source {
                    change.required_sources.insert(grant.clone());
                }
                if goal.next_trigger_ms.is_some() {
                    goal.waiting_for_trigger = true;
                }
            }
            valid_identity(run_id)?;
            if snapshot.round.is_some() {
                return Err(WorkError::Invalid("run identity already exists"));
            }
            bounded_unique(inputs, MAX_ROUND_INPUTS)?;
            if snapshot.inputs.len() != inputs.len() {
                return Err(WorkError::NotFound);
            }
            for input in &snapshot.inputs {
                if input.value.status != InputStatus::Pending
                    || input.value.cycle_no != change.state.cycle_no
                {
                    return Err(WorkError::Invalid(
                        "round input is not pending in this cycle",
                    ));
                }
                change.required_sources.insert(input.value.source.clone());
            }
            if change.state.pending_inputs > 0 && inputs.is_empty() {
                return Err(WorkError::Invalid(
                    "pending input cannot be skipped by an empty round",
                ));
            }
            change.event = WorkEventKind::RoundReserved;
            change.state.answer_priority = false;
            change.run_id = Some(run_id.clone());
            change.state.active_run = Some(run_id.clone());
            change.state.execution_sealed = false;
            change.state.stop_requested = false;
            change.state.ready = false;
            change.required_sources.extend(snapshot.spec.sources());
            change.records.push(RecordChange::Round(Stored {
                revision: 0,
                value: ExecutionRound {
                    run_id: run_id.clone(),
                    binding: *binding,
                    spec_revision: change.state.spec_revision,
                    control_revision: change.state.control_revision,
                    inputs: inputs.clone(),
                    history: None,
                    report_submitted: false,
                    status: RoundStatus::Reserved,
                },
            }));
        }
        InternalAction::DeliverInputs {
            binding,
            run_id,
            history,
        } => {
            let mut round = checked_round(snapshot, binding, run_id)?;
            if snapshot.state.binding().as_ref() != Some(binding)
                || round.value.status != RoundStatus::Reserved
                || snapshot.state.active_run.as_deref() != Some(run_id)
            {
                return Err(WorkError::StaleExecution);
            }
            // This is a receipt for history already written, so a concurrent
            // pause does not erase it. It grants no permission to dispatch.
            round.value.history = Some(history.clone());
            round.value.status = RoundStatus::Delivered;
            change.event = WorkEventKind::InputsDelivered;
            change.run_id = Some(run_id.clone());
            change.source = Some(history.clone());
            change.required_sources.insert(history.clone());
            for mut input in snapshot.inputs.clone() {
                input.value.last_delivered_run = Some(run_id.clone());
                change.records.push(RecordChange::Input(input));
            }
            change.records.push(RecordChange::Round(round));
        }
        InternalAction::Report {
            binding,
            run_id,
            proposal,
        } => {
            let mut round = checked_round(snapshot, binding, run_id)?;
            if round.value.history.is_none() {
                return Err(WorkError::Invalid(
                    "report preceded persistent input delivery",
                ));
            }
            if round.value.report_submitted {
                return Err(WorkError::Invalid("round already has a report"));
            }
            validate_report(snapshot, &round.value, proposal)?;
            change.event = WorkEventKind::ReportProposed;
            change.run_id = Some(run_id.clone());
            change.source = Some(proposal.report.clone());
            round.value.report_submitted = true;
            if change.state.active_run.as_deref() == Some(run_id) {
                change.state.execution_sealed = true;
            }
            change.required_sources.extend(report_sources(proposal));
            change.records.push(RecordChange::Report(ReportProposal {
                run_id: run_id.clone(),
                binding: *binding,
                spec_revision: round.value.spec_revision,
                draft: proposal.clone(),
            }));
            change.records.push(RecordChange::Round(round));
        }
        InternalAction::RequireRecovery { reason } => {
            change.event = WorkEventKind::RecoveryRequired;
            if *reason == RecoveryReason::AwaitingResume {
                change.state.resume_interrupted = change.state.active_run.is_some()
                    || change.state.recovery.contains(&RecoveryReason::Interrupted);
            }
            change.state.recovery.insert(*reason);
            request_stop(&mut change)?;
        }
        InternalAction::ResolveRecovery { reason, evidence } => {
            change.event = WorkEventKind::RecoveryResolved;
            if *reason == RecoveryReason::AwaitingResume {
                return Err(WorkError::Unauthorized);
            }
            if change.state.active_run.is_some() {
                return Err(WorkError::Blocked(
                    "execution must settle before resolving recovery",
                ));
            }
            change.required_sources.insert(evidence.clone());
            change.required_sources.extend(snapshot.spec.sources());
            change.state.recovery.remove(reason);
            change.state.ready = true;
        }
        InternalAction::RetireUnclaimed { .. }
        | InternalAction::ParkRecoveredChild { .. }
        | InternalAction::FinishRound { .. } => {
            unreachable!("handled before other internal commands")
        }
    }
    Ok(change)
}

pub(crate) fn start(
    snapshot: &Snapshot,
    event: WorkEventKind,
    source: Option<RecordPin>,
    now: u64,
) -> WorkResult<Change> {
    let mut state = snapshot.state.clone();
    state.revision = next(state.revision)?;
    state.updated_at_ms = now.max(next(state.updated_at_ms)?);
    Ok(Change::new(state, event, source))
}

pub(crate) fn next(value: u64) -> WorkResult<u64> {
    value.checked_add(1).ok_or(WorkError::LimitExceeded)
}

fn require_open(state: &WorkState) -> WorkResult<()> {
    if state.outcome.is_some() {
        Err(WorkError::Blocked("work has ended"))
    } else {
        Ok(())
    }
}

fn append_input(change: &mut Change, source: RecordPin, purpose: InputPurpose) -> WorkResult<()> {
    change.state.input_sequence = next(change.state.input_sequence)?;
    change.state.pending_inputs = next(change.state.pending_inputs)?;
    change.state.current_delivery = None;
    change.state.ready = true;
    change.required_sources.insert(source.clone());
    change.records.push(RecordChange::Input(Stored {
        revision: 0,
        value: WorkInput {
            sequence: change.state.input_sequence,
            cycle_no: change.state.cycle_no,
            source,
            purpose,
            status: InputStatus::Pending,
            last_delivered_run: None,
            received_at_ms: change.state.updated_at_ms,
        },
    }));
    change.input_sequence = Some(change.state.input_sequence);
    Ok(())
}

fn replace_spec(
    change: &mut Change,
    definition: &SpecDraft,
    previous: &WorkSpec,
    user: &UserAuthority,
) -> WorkResult<()> {
    change.state.spec_revision = next(change.state.spec_revision)?;
    change.state.current_delivery = None;
    let mut definition = definition.clone();
    if definition.personal_goal.is_none() {
        definition.personal_goal = previous.definition.personal_goal.clone();
    }
    change.state.personal_goal = definition
        .personal_goal
        .as_ref()
        .map(|p| super::GoalState::pending(p, change.state.personal_goal.as_ref()));
    let spec = WorkSpec {
        revision: change.state.spec_revision,
        definition,
        authorization_source: user.source.clone(),
    };
    change.required_sources.extend(spec.sources());
    change.records.push(RecordChange::Spec(spec));
    Ok(())
}

fn request_stop(change: &mut Change) -> WorkResult<()> {
    change.state.control_revision = next(change.state.control_revision)?;
    change.state.stop_requested = change.state.active_run.is_some();
    Ok(())
}

fn supersede_attention(snapshot: &Snapshot, change: &mut Change) -> WorkResult<()> {
    if let Some(mut attention) = snapshot.attention.clone() {
        attention.value.status = AttentionStatus::Superseded;
        attention.value.revision = next(attention.value.revision)?;
        change.records.push(RecordChange::Attention(attention));
        change.state.attention = None;
    }
    Ok(())
}

pub(crate) fn complete(
    change: &mut Change,
    mut cycle: Stored<WorkCycle>,
    version: u64,
    method: CompletionPolicy,
    user: Option<RecordPin>,
) {
    let completion = Completion {
        delivery_version: version,
        spec_revision: change.state.spec_revision,
        method,
        at_ms: change.state.updated_at_ms,
    };
    let outcome = CycleOutcome::Completed { completion };
    cycle.value.outcome = Some(outcome.clone());
    cycle.value.acceptance = user.map(|source| Acceptance {
        delivery_version: version,
        spec_revision: change.state.spec_revision,
        source,
        at_ms: change.state.updated_at_ms,
    });
    change.state.outcome = Some(outcome);
    change.state.ready = false;
    change.records.push(RecordChange::Cycle(cycle));
}

pub(crate) fn checked_round(
    snapshot: &Snapshot,
    binding: &miumiu_core::WorkBinding,
    run_id: &str,
) -> WorkResult<Stored<ExecutionRound>> {
    let round = snapshot.round.clone().ok_or(WorkError::NotFound)?;
    if round.value.binding != *binding || round.value.run_id != run_id {
        return Err(WorkError::StaleExecution);
    }
    Ok(round)
}

pub(crate) fn report_sources(proposal: &ReportDraft) -> BTreeSet<RecordPin> {
    let mut pins = BTreeSet::from([proposal.report.clone()]);
    pins.extend(proposal.new_sources.iter().cloned());
    for artifact in &proposal.artifacts {
        pins.insert(artifact.artifact.clone());
        pins.extend(artifact.evidence.iter().cloned());
    }
    match &proposal.next {
        ReportNext::Continue { next_action } => {
            pins.insert(next_action.clone());
        }
        ReportNext::NeedDecision {
            question, choices, ..
        } => {
            pins.insert(question.clone());
            pins.extend(choices.iter().cloned());
        }
        _ => {}
    }
    pins
}

fn validate_report(
    snapshot: &Snapshot,
    round: &ExecutionRound,
    proposal: &ReportDraft,
) -> WorkResult<()> {
    bounded_unique(&proposal.processed_inputs, MAX_ROUND_INPUTS)?;
    if proposal
        .processed_inputs
        .iter()
        .any(|sequence| !round.inputs.contains(sequence))
    {
        return Err(WorkError::Invalid(
            "report claims input absent from its round",
        ));
    }
    let requirements = report_requirement_keys(&proposal.artifacts)?;
    if let ReportNext::NeedDecision { choices, .. } = &proposal.next {
        if choices.len() > 8 {
            return Err(WorkError::LimitExceeded);
        }
    }
    // A stale report is still evidence. Only the specification under which it
    // ran can determine whether it fulfilled the delivery requirements.
    if matches!(proposal.next, ReportNext::Deliver) && snapshot.spec.revision == round.spec_revision
    {
        for required in &snapshot.spec.definition.requirements {
            if !requirements.contains(&required.key) {
                return Err(WorkError::Invalid("required artifact is missing"));
            }
        }
    }
    Ok(())
}

/// Used by the report tool before saving text and by the durable transition.
pub(super) fn report_requirement_keys(
    artifacts: &[ArtifactEvidence],
) -> WorkResult<BTreeSet<&String>> {
    let mut requirements = BTreeSet::new();
    if artifacts.len() > MAX_DELIVERABLES {
        return Err(WorkError::LimitExceeded);
    }
    for artifact in artifacts {
        if !requirements.insert(&artifact.requirement) {
            return Err(WorkError::Invalid("duplicate artifact requirement"));
        }
    }
    Ok(requirements)
}

fn validate_spec(spec: &SpecDraft, user: &UserAuthority) -> WorkResult<()> {
    if let Some(g) = &spec.personal_goal {
        if g.session.trim().is_empty()
            || g.session.len() > 128
            || g.session.chars().any(char::is_control)
            || g.max_rounds == 0
            || g.schedule
                .as_ref()
                .is_some_and(|s| s.interval_seconds == Some(0) || s.first_at.timestamp_millis() < 0)
        {
            return Err(WorkError::Invalid("invalid personal goal"));
        }
    }
    if spec.requirements.is_empty()
        || spec.requirements.len() > MAX_DELIVERABLES
        || spec.constraints.len() > 32
        || spec.mandate.resources.len() > 32
        || spec.mandate.features.grants.len() > 64
    {
        return Err(WorkError::LimitExceeded);
    }
    spec.mandate
        .features
        .ensure_attenuates(&user.features)
        .map_err(|_| WorkError::Unauthorized)?;
    if spec.mandate.features != user.features {
        let instances = spec
            .mandate
            .features
            .grants
            .keys()
            .map(|id| id.as_str())
            .collect::<Vec<_>>();
        let canonical = user
            .features
            .attenuate(&spec.mandate.features.profile_id, &instances)
            .map_err(|_| WorkError::Unauthorized)?;
        if canonical != spec.mandate.features {
            return Err(WorkError::Invalid(
                "feature snapshot identity does not match its grants",
            ));
        }
    }
    if !spec.mandate.orchestration.iter().all(|way| {
        crate::work::contracts::orchestration_compiled(*way)
            && spec.mandate.features.contains_feature_id(way.feature())
    }) {
        return Err(WorkError::Unauthorized);
    }
    if spec.mandate.features.profile_revision == 0 || spec.mandate.features.digest.len() != 64 {
        return Err(WorkError::Invalid("invalid feature snapshot identity"));
    }
    let mut requirements = BTreeSet::new();
    for requirement in &spec.requirements {
        valid_identity(&requirement.key)?;
        if !requirements.insert(&requirement.key) {
            return Err(WorkError::Invalid("duplicate delivery requirement"));
        }
    }
    for resource in &spec.mandate.resources {
        match resource {
            WorkResource::Directory { path, .. } => {
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(WorkError::Invalid(
                        "directory grant requires an absolute path without parent traversal",
                    ));
                }
            }
            WorkResource::WebOrigin { origin } => {
                let url = reqwest::Url::parse(origin)
                    .map_err(|_| WorkError::Invalid("invalid web origin"))?;
                if !matches!(url.scheme(), "https" | "http")
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.path() != "/"
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(WorkError::Invalid("web grant must be an HTTP origin"));
                }
            }
            WorkResource::CodingProject(project) => {
                if !project.valid_resolved()
                    || !spec.mandate.actions.contains(&WorkAction::ModifyFiles)
                    || !spec
                        .mandate
                        .features
                        .contains_feature_id(crate::features::WORKSPACE_WRITE)
                    || project.shell
                        && (!spec.mandate.actions.contains(&WorkAction::ExecuteShell)
                            || !spec
                                .mandate
                                .features
                                .contains_feature_id(crate::features::PROCESS_SHELL))
                {
                    return Err(WorkError::Unauthorized);
                }
            }
            WorkResource::WorkArtifacts => {}
        }
    }
    Ok(())
}

pub(crate) fn valid_identity(value: &str) -> WorkResult<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        Err(WorkError::Invalid("invalid identity"))
    } else {
        Ok(())
    }
}

pub(crate) fn bounded_unique(values: &[u64], max: usize) -> WorkResult<()> {
    if values.len() > max {
        return Err(WorkError::LimitExceeded);
    }
    if values.iter().any(|v| *v == 0)
        || values.iter().collect::<BTreeSet<_>>().len() != values.len()
    {
        return Err(WorkError::Invalid(
            "input identities must be distinct and positive",
        ));
    }
    Ok(())
}
