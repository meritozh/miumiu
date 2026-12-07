//! Domain decisions only. I/O and locking belong to the engine/store.
use super::{contracts::*, model::*};
use miumiu_core::{AssignmentId, WorkId};
use mmdb::context::RecordPin;
use std::collections::BTreeSet;

pub(crate) fn create(
    spec: &SpecDraft,
    related_work: Option<WorkId>,
    user: &UserAuthority,
    now: u64,
) -> WorkResult<Change> {
    validate_spec(spec, user)?;
    let id = WorkId::new();
    let spec = WorkSpec {
        revision: 1,
        definition: spec.clone(),
        authorization_source: user.source.clone(),
    };
    let state = WorkState {
        core: WorkCore {
            personal_goal: spec
                .definition
                .personal_goal
                .as_ref()
                .map(|g| super::GoalState::pending(g, None)),
            work_id: id,
            revision: 1,
            cycle_no: 1,
            control_revision: 1,
            pause: None,
            outcome: None,
            recovery: BTreeSet::new(),
            active_run: None,
            execution_sealed: false,
            stop_requested: false,
            pending_inputs: 0,
            attention: None,
            current_delivery: None,
            related_work,
            created_at_ms: now,
            updated_at_ms: now,
        },
        schema_version: SCHEMA_VERSION,
        continuation: None,
        queue_cursor: 0,
        spec_revision: 1,
        assignment_generation: 0,
        assignment: None,
        input_sequence: 0,
        attention_sequence: 0,
        delivery_sequence: 0,
        ready: true,
        answer_priority: false,
        continue_after_stop: false,
        has_external_write: false,
        last_progress: None,
        origin: user.source.clone(),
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
    action: &WorkUserAction,
    spec: Option<&SpecDraft>,
    user: &UserAuthority,
    now: u64,
) -> WorkResult<Change> {
    if let WorkUserAction::FollowUp {
        amendment,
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
            return reopen_work(snapshot, spec, user, now);
        }
        require_open(&snapshot.state)?;
        if amendment.is_some() && answer.is_some() {
            return Err(WorkError::Invalid(
                "revise the question's specification or answer its old version, not both",
            ));
        }
        let mut change = if amendment.is_some() {
            let revised = spec.ok_or(WorkError::Invalid("missing revised specification"))?;
            let mut change = start(
                snapshot,
                WorkEventKind::SpecRevised,
                Some(user.source.clone()),
                now,
            )?;
            validate_spec(revised, user)?;
            replace_spec(&mut change, revised, &snapshot.spec, user)?;
            supersede_attention(snapshot, &mut change)?;
            append_input(&mut change, user.source.clone(), InputPurpose::Instruction)?;
            request_stop(&mut change)?;
            change
        } else if let Some(answer) = answer {
            self::user(
                snapshot,
                &WorkUserAction::Answer {
                    attention: answer.attention,
                    expected_attention_revision: answer.revision,
                },
                None,
                user,
                now,
            )?
        } else {
            self::user(
                snapshot,
                &WorkUserAction::Append { purpose: *purpose },
                None,
                user,
                now,
            )?
        };
        if *resume {
            resume_work(&mut change, snapshot)?;
            if change.state.active_run.is_some() {
                if change.state.stop_requested {
                    change.state.continue_after_stop = true;
                }
            } else {
                retry_settled_work(&mut change, snapshot)?;
            }
        }
        return Ok(change);
    }
    if matches!(action, WorkUserAction::Reopen { .. }) {
        return reopen_work(snapshot, spec, user, now);
    }
    let mut change = start(
        snapshot,
        WorkEventKind::InputReceived,
        Some(user.source.clone()),
        now,
    )?;
    require_open(&change.state)?;
    match action {
        WorkUserAction::ReviewPlan { approved } => {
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
        WorkUserAction::FollowUp { .. } | WorkUserAction::Reopen { .. } => {
            unreachable!("handled above")
        }
        WorkUserAction::Append { purpose } => {
            if *purpose == InputPurpose::Answer {
                return Err(WorkError::Unauthorized);
            }
            append_input(&mut change, user.source.clone(), *purpose)?;
        }
        WorkUserAction::Revise { .. } => {
            let revised = spec.ok_or(WorkError::Invalid("missing revised specification"))?;
            validate_spec(revised, user)?;
            change.event = WorkEventKind::SpecRevised;
            replace_spec(&mut change, revised, &snapshot.spec, user)?;
            supersede_attention(snapshot, &mut change)?;
            append_input(&mut change, user.source.clone(), InputPurpose::Instruction)?;
            request_stop(&mut change)?;
        }
        WorkUserAction::Pause => {
            change.event = WorkEventKind::Paused;
            change.state.continue_after_stop = false;
            change.state.pause = Some(ControlFact {
                source: user.source.clone(),
                at_ms: now,
            });
            request_stop(&mut change)?;
        }
        WorkUserAction::Resume => {
            change.event = WorkEventKind::Resumed;
            resume_work(&mut change, snapshot)?;
        }
        WorkUserAction::Cancel => {
            change.event = WorkEventKind::Cancelled;
            let outcome = CycleOutcome::Cancelled {
                source: user.source.clone(),
                at_ms: now,
            };
            change.state.continue_after_stop = false;
            change.state.outcome = Some(outcome.clone());
            change.state.ready = false;
            change.state.current_delivery = None;
            supersede_attention(snapshot, &mut change)?;
            let mut cycle = snapshot.cycle.clone();
            cycle.value.outcome = Some(outcome);
            change.records.push(RecordChange::Cycle(cycle));
            request_stop(&mut change)?;
        }
        WorkUserAction::Answer {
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
        WorkUserAction::Accept {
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
        WorkUserAction::Retry => {
            change.event = WorkEventKind::RetryRequested;
            retry_settled_work(&mut change, snapshot)?;
        }
    }
    Ok(change)
}

fn reopen_work(
    snapshot: &Snapshot,
    spec: Option<&SpecDraft>,
    user: &UserAuthority,
    now: u64,
) -> WorkResult<Change> {
    let mut change = start(
        snapshot,
        WorkEventKind::Reopened,
        Some(user.source.clone()),
        now,
    )?;
    if !matches!(change.state.outcome, Some(CycleOutcome::Completed { .. }))
        || change.state.active_run.is_some()
    {
        return Err(WorkError::Blocked("only a completed work can be reopened"));
    }
    change.state.cycle_no = next(change.state.cycle_no)?;
    change.state.control_revision = next(change.state.control_revision)?;
    change.state.assignment = None;
    change.state.continuation = None;
    change.state.outcome = None;
    change.state.pause = None;
    change.state.recovery.clear();
    change.state.continue_after_stop = false;
    change.state.has_external_write = false;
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
    let updated_at_ms = change.state.updated_at_ms;
    if change.state.pause.is_some() || !change.state.recovery.is_empty() {
        if let Some(goal) = &mut change.state.personal_goal {
            goal.eligible_since_ms = updated_at_ms;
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
        .remove(&RecoveryReason::AwaitingResume)
    {
        change.state.recovery.remove(&RecoveryReason::Interrupted);
    }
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
    if let InternalAction::FinishRound {
        binding,
        run_id,
        outcome,
        parked_child,
        unclaimed,
    } = action
    {
        let state = &snapshot.state;
        if *unclaimed {
            let round = checked_round(snapshot, binding, run_id)?;
            if state.active_run.as_deref() != Some(run_id)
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
                || (state.assignment.is_none() && state.current_continuation().is_none())
            {
                return Err(WorkError::StaleExecution);
            }
            let mut change = finish_round(
                snapshot,
                binding,
                run_id,
                RoundOutcome::Interrupted,
                now,
                sources_current,
            )?;
            change.state.recovery.remove(&RecoveryReason::Interrupted);
            change.state.continuation = state.continuation.clone();
            return Ok(change);
        }
        if let Some(child) = parked_child {
            let round = checked_round(snapshot, binding, run_id)?;
            if state.active_run.as_deref() != Some(run_id)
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
            let mut change = finish_round(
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
                next_action: String::new(),
                child: Some(child.clone()),
                recovered: None,
            });
            return Ok(change);
        }
        return finish_round(snapshot, binding, run_id, *outcome, now, sources_current);
    }
    let mut change = start(snapshot, WorkEventKind::Assigned, None, now)?;
    change.execution_binding = match action {
        InternalAction::ReserveRound { binding, .. }
        | InternalAction::DeliverInputs { binding, .. }
        | InternalAction::Report { binding, .. } => Some(*binding),
        _ => None,
    };
    match action {
        InternalAction::DeliverScheduled {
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
            let grant = goal.review_source.clone().ok_or(WorkError::Unauthorized)?;
            let (occurrence, next, deliver) = schedule.occurrence(
                *due_ms,
                *observed_at_ms,
                goal.eligible_since_ms.max(*running_since_ms),
            )?;
            goal.last_trigger_ms = Some(occurrence);
            goal.next_trigger_ms = next;
            change.required_sources.insert(grant.clone());
            change.required_sources.extend(snapshot.spec.sources());
            change.source = Some(grant.clone());
            if deliver {
                goal.waiting_for_trigger = false;
                append_input(&mut change, grant, InputPurpose::Material)?;
                change.event = WorkEventKind::ScheduledInput;
            } else {
                change.event = WorkEventKind::ScheduledOccurrenceSkipped;
            }
        }
        InternalAction::Assign {
            session_id,
            environment_id,
            prior,
        } => {
            require_open(&change.state)?;
            if !change.state.can_run() {
                return Err(if prior.is_some() {
                    WorkError::StaleExecution
                } else {
                    WorkError::Blocked("work is not ready to assign")
                });
            }
            valid_identity(session_id)?;
            if let Some(environment) = environment_id {
                valid_identity(environment)?;
            }
            if let Some(prior_binding) = prior {
                if change.state.binding() != Some(*prior_binding) {
                    return Err(WorkError::StaleExecution);
                }
                change.event = WorkEventKind::ContinuationRecovered;
                if let Some(cp) = &change.state.continuation {
                    if cp.recovered.is_some()
                        || cp.binding != *prior_binding
                        || cp.spec_revision != change.state.spec_revision
                        || cp.control_revision != change.state.control_revision
                    {
                        return Err(WorkError::StaleExecution);
                    }
                    change.run_id = Some(cp.run_id.clone());
                }
            }
            change.state.assignment_generation = next(change.state.assignment_generation)?;
            change.state.assignment = Some(AssignmentId::new());
            let binding = change.state.binding().expect("assignment was created");
            if prior.is_some() {
                if let Some(cp) = change.state.continuation.as_mut() {
                    cp.recovered = Some(binding);
                }
            }
            change.records.push(RecordChange::Assignment(Assignment {
                binding,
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
            change.state.continue_after_stop = false;
            change.state.recovery.insert(*reason);
            request_stop(&mut change)?;
        }
        InternalAction::FinishRound { .. } => {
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
    match &proposal.next {
        ReportNext::Continue { next_action } => valid_text(next_action, "invalid next action")?,
        ReportNext::NeedDecision {
            question, choices, ..
        } => {
            valid_text(question, "invalid question")?;
            if choices.len() > 8 {
                return Err(WorkError::LimitExceeded);
            }
            for choice in choices {
                valid_text(choice, "invalid choice")?;
            }
        }
        ReportNext::Deliver if snapshot.spec.revision == round.spec_revision => {
            for required in &snapshot.spec.definition.requirements {
                if !requirements.contains(&required.key) {
                    return Err(WorkError::Invalid("required artifact is missing"));
                }
            }
        }
        ReportNext::Deliver => {}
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

fn valid_text(value: &str, err: &'static str) -> WorkResult<()> {
    if value.trim().is_empty() || value.len() > 32 * 1024 {
        Err(WorkError::Invalid(err))
    } else {
        Ok(())
    }
}

fn validate_spec(spec: &SpecDraft, user: &UserAuthority) -> WorkResult<()> {
    if let Some(g) = &spec.personal_goal {
        g.validate()?;
    }
    valid_text(&spec.goal, "invalid goal")?;
    if spec.requirements.is_empty()
        || spec.requirements.len() > MAX_DELIVERABLES
        || spec.constraints.len() > 64
        || spec.related_artifacts.len() > MAX_DELIVERABLES
        || spec.mandate.resources.len() > 32
        || spec.mandate.features.grants.len() > 64
    {
        return Err(WorkError::LimitExceeded);
    }
    for c in &spec.constraints {
        valid_text(c, "invalid constraint")?;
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
        valid_text(&requirement.description, "invalid requirement description")?;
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

fn finish_round(
    snapshot: &Snapshot,
    binding: &miumiu_core::WorkBinding,
    run_id: &str,
    outcome: RoundOutcome,
    now: u64,
    sources_current: bool,
) -> WorkResult<Change> {
    let mut round = checked_round(snapshot, binding, run_id)?;
    if matches!(round.value.status, RoundStatus::Settled { .. }) {
        return Err(WorkError::Invalid("round is already settled"));
    }
    let mut change = start(snapshot, WorkEventKind::RoundFinished, None, now)?;
    change.run_id = Some(run_id.into());
    change.execution_binding = Some(*binding);
    change.source = snapshot
        .report
        .as_ref()
        .map(|report| report.draft.report.clone());
    let is_current = change.state.binding().as_ref() == Some(binding)
        && change.state.active_run.as_deref() == Some(run_id);
    let mut applied = false;
    if is_current {
        change.state.continuation = None;
        let authorized_continuation = change.state.continue_after_stop
            && change.state.stop_requested
            && change.state.pause.is_none()
            && outcome == RoundOutcome::Interrupted;
        change.state.continue_after_stop = false;
        change.state.active_run = None;
        change.state.execution_sealed = false;
        change.state.stop_requested = false;
        if outcome == RoundOutcome::EffectUnknown {
            change.state.recovery.insert(RecoveryReason::UnknownEffects);
        }
        if change.state.outcome.is_none() {
            if outcome != RoundOutcome::Succeeded {
                if outcome != RoundOutcome::EffectUnknown
                    && change.state.pause.is_none()
                    && !authorized_continuation
                {
                    change.state.recovery.insert(RecoveryReason::Interrupted);
                }
                change.state.ready = true;
            } else if round.value.spec_revision != change.state.spec_revision
                || change.state.pause.is_some()
                || !change.state.recovery.is_empty()
                || round.value.control_revision != change.state.control_revision
            {
                change.state.ready = true;
            } else if let Some(report) = &snapshot.report {
                if sources_current {
                    apply_report(snapshot, &mut change, report)?;
                    applied = true;
                } else {
                    change
                        .state
                        .recovery
                        .insert(RecoveryReason::SourceUnavailable);
                    change.state.ready = true;
                }
            } else {
                change.state.recovery.insert(RecoveryReason::MissingReport);
                change.state.ready = true;
            }
        }
    }
    round.value.status = RoundStatus::Settled {
        outcome,
        report_applied: applied,
    };
    change.records.push(RecordChange::Round(round));
    Ok(change)
}

fn apply_report(
    snapshot: &Snapshot,
    change: &mut Change,
    report: &ReportProposal,
) -> WorkResult<()> {
    let proposal = &report.draft;
    change.required_sources.extend(snapshot.spec.sources());
    change.required_sources.extend(report_sources(proposal));
    let mut processed = Vec::new();
    for mut input in snapshot.inputs.clone() {
        if proposal.processed_inputs.contains(&input.value.sequence) {
            if input.value.status != InputStatus::Pending
                || input.value.last_delivered_run.as_deref() != Some(&report.run_id)
            {
                return Err(WorkError::Corrupt(
                    "reported input lacks a current delivery receipt".into(),
                ));
            }
            change.required_sources.insert(input.value.source.clone());
            input.value.status = InputStatus::Processed {
                run_id: report.run_id.clone(),
            };
            change.state.pending_inputs = change
                .state
                .pending_inputs
                .checked_sub(1)
                .ok_or_else(|| WorkError::Corrupt("negative pending input count".into()))?;
            processed.push(input.value.sequence);
            change.records.push(RecordChange::Input(input));
        }
    }
    if processed.len() != proposal.processed_inputs.len() {
        return Err(WorkError::Corrupt(
            "report input manifest is incomplete".into(),
        ));
    }
    let mut evidence = proposal
        .new_sources
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    evidence.extend(proposal.artifacts.iter().map(|a| a.artifact.clone()));
    let new_evidence = evidence
        .difference(&snapshot.seen_evidence)
        .cloned()
        .collect::<Vec<_>>();
    for source in &new_evidence {
        change
            .records
            .push(RecordChange::ProgressEvidence(ProgressEvidence {
                cycle_no: change.state.cycle_no,
                source: source.clone(),
                run_id: report.run_id.clone(),
            }));
    }
    match &proposal.next {
        ReportNext::Continue { next_action } => {
            change.state.continuation = Some(Continuation {
                run_id: report.run_id.clone(),
                binding: report.binding,
                spec_revision: change.state.spec_revision,
                control_revision: change.state.control_revision,
                next_action: next_action.clone(),
                recovered: None,
                child: None,
            });
            let mut sources = proposal.new_sources.clone();
            sources.sort();
            sources.dedup();
            let mut artifacts = proposal
                .artifacts
                .iter()
                .map(|a| &a.artifact)
                .collect::<Vec<_>>();
            artifacts.sort();
            artifacts.dedup();
            processed.sort();
            let fingerprint =
                blake3::hash(&serde_json::to_vec(&(&sources, &artifacts, &processed))?)
                    .to_hex()
                    .to_string();
            if (new_evidence.is_empty() && processed.is_empty())
                || change.state.last_progress.as_ref() == Some(&fingerprint)
            {
                change.state.recovery.insert(RecoveryReason::NoProgress);
            } else {
                change.state.last_progress = Some(fingerprint);
            }
            change.state.ready = true;
        }
        ReportNext::NeedDecision {
            question,
            choices,
            child,
        } => {
            if child.is_none() && change.state.pending_inputs > 0 {
                change.state.ready = true;
            } else {
                change.state.attention_sequence = next(change.state.attention_sequence)?;
                let id = change.state.attention_sequence;
                change.state.attention = Some(id);
                change.state.ready = false;
                change.attention = Some(id);
                change.records.push(RecordChange::Attention(Stored {
                    revision: 0,
                    value: Attention {
                        child: child.clone(),
                        child_answer: None,
                        id,
                        revision: 1,
                        cycle_no: change.state.cycle_no,
                        spec_revision: change.state.spec_revision,
                        question: question.clone(),
                        choices: choices.clone(),
                        status: AttentionStatus::Pending,
                    },
                }));
            }
        }
        ReportNext::Deliver => {
            if change.state.pending_inputs > 0 {
                change.state.ready = true;
            } else {
                change.state.delivery_sequence = next(change.state.delivery_sequence)?;
                let version = change.state.delivery_sequence;
                change.state.current_delivery = Some(version);
                change.state.ready = false;
                change.delivery_version = Some(version);
                change.records.push(RecordChange::Delivery(Delivery {
                    version,
                    cycle_no: change.state.cycle_no,
                    spec_revision: change.state.spec_revision,
                    run_id: report.run_id.clone(),
                    report: proposal.report.clone(),
                    artifacts: proposal.artifacts.clone(),
                    created_at_ms: change.state.updated_at_ms,
                }));
                if snapshot.spec.definition.completion == CompletionPolicy::OnDelivery {
                    complete(
                        change,
                        snapshot.cycle.clone(),
                        version,
                        CompletionPolicy::OnDelivery,
                        None,
                    );
                }
            }
        }
    }
    Ok(())
}
