//! One owner for bounded execution slots. Durable indices select work; wakeups only
//! reduce latency. No restored identity grants a right to replay execution.
use super::{
    context::operation,
    execution::WorkExecutionStart,
    model::{ExecutionRound, RoundStatus, WorkState},
    store::round_key,
    *,
};
use crate::{
    runtime::{
        chat_runtime::SessionRuntime,
        run::{RunEngine, RunStatus},
    },
    tools::registry::ToolRegistry,
};
use miumiu_core::WorkId;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::Mutex, task::JoinHandle};

pub(crate) struct WorkDriver {
    runtime: Arc<WorkRuntime>,
    runs: Arc<RunEngine>,
    sessions: Arc<SessionRuntime>,
    tools: Arc<ToolRegistry>,
    max_active: usize,
    graph_recovered: bool,
    stopping: AtomicBool,
    force_stop: AtomicBool,
    task: Mutex<Option<JoinHandle<anyhow::Result<()>>>>,
}

impl WorkDriver {
    #[cfg(test)]
    pub async fn start(
        runtime: Arc<WorkRuntime>,
        runs: Arc<RunEngine>,
        sessions: Arc<SessionRuntime>,
        tools: Arc<ToolRegistry>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::start_with_limits(1, false, runtime, runs, sessions, tools).await
    }

    pub async fn start_with_limits(
        max_active: usize,
        graph_recovered: bool,
        runtime: Arc<WorkRuntime>,
        runs: Arc<RunEngine>,
        sessions: Arc<SessionRuntime>,
        tools: Arc<ToolRegistry>,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!((1..=4).contains(&max_active), "invalid work slot count");
        let driver = Arc::new(Self {
            runtime,
            max_active,
            graph_recovered,
            runs,
            sessions,
            tools,
            stopping: AtomicBool::new(false),
            force_stop: AtomicBool::new(false),
            task: Mutex::new(None),
        });
        driver.recover().await?;
        driver.runtime.open_admission();
        let owner = driver.clone();
        *driver.task.lock().await = Some(tokio::spawn(async move { owner.run().await }));
        Ok(driver)
    }

    pub async fn stop(&self, timeout: Duration) -> anyhow::Result<()> {
        self.stopping.store(true, Ordering::Release);
        self.runtime.close_admission();
        let recovery = (|| -> WorkResult<()> {
            self.freeze_ready()?;
            let mut after = None;
            loop {
                let page = self.runtime.engine.store.unfinished(after.as_deref(), 50)?;
                for work in page.items {
                    // A sealed report forbids further dispatch; permit its
                    // actual receipt to settle without adding a stop condition.
                    if !work.execution_sealed {
                        self.require_recovery(work.work_id, RecoveryReason::AwaitingResume)?;
                    }
                }
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
            Ok(())
        })();
        self.runtime.wake.notify_one();
        let mut slot = self.task.lock().await;
        let mut outcome = recovery.map_err(anyhow::Error::from);
        if let Some(task) = slot.as_mut() {
            match tokio::time::timeout(timeout, &mut *task).await {
                Ok(result) => {
                    let joined = result.map_err(anyhow::Error::from).and_then(|r| r);
                    if outcome.is_ok() {
                        outcome = joined;
                    }
                }
                Err(_) => {
                    self.force_stop.store(true, Ordering::Release);
                    self.runtime.wake.notify_one();
                    let cleanup = (&mut *task).await;
                    slot.take();
                    self.runtime.quiesce().await;
                    self.sessions.drain_execution_storage().await;
                    if let Err(error) = cleanup {
                        tracing::error!(%error, "work driver cleanup failed");
                    }
                    anyhow::bail!("work shutdown timed out; interrupted execution and unresolved usage remain durable");
                }
            }
        }
        slot.take();
        self.runtime.quiesce().await;
        self.sessions.drain_execution_storage().await;
        outcome
    }

    async fn recover(&self) -> anyhow::Result<()> {
        self.runtime.recover_intake()?;
        let ledger =
            crate::harness::ledger::AttemptLedger::new(self.runtime.engine.runtime.shared_state());
        for record in ledger
            .pending_projections()?
            .into_iter()
            .filter(|a| a.work.is_some() && a.handoff.is_none())
        {
            if let Err(error) = self.reconcile_attempt(&record).await {
                tracing::warn!(attempt_id=%record.key.attempt_id,%error,"Work harness outcome remains pending");
            }
        }
        let mut after = None;
        loop {
            let page = self.runtime.engine.store.unfinished(after.as_deref(), 50)?;
            for work in page.items {
                if let Some(run_id) = work.active_run.as_ref() {
                    if ledger
                        .current(run_id)?
                        .is_some_and(|a| !a.phase.is_terminal() || a.handoff.is_some())
                    {
                        continue;
                    }
                }
                if !self.retire_unclaimed(&work)? && !self.park_safe_child(&work)? {
                    self.settle(work.work_id)?;
                }
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        self.visit_ready(|w| self.recover_ready(w))?;
        Ok(())
    }

    fn freeze_ready(&self) -> WorkResult<()> {
        self.visit_ready(|w| {
            if w.conditional_restart {
                Ok(())
            } else {
                self.require_recovery(w.work_id, RecoveryReason::AwaitingResume)
            }
        })
    }

    fn visit_ready(&self, mut check: impl FnMut(WorkState) -> WorkResult<()>) -> WorkResult<()> {
        let mut after = None;
        loop {
            let page = self.runtime.engine.store.ready(after.as_deref(), 50)?;
            for work in page.items {
                check(work)?;
            }
            after = page.next;
            if after.is_none() {
                return Ok(());
            }
        }
    }

    fn require_recovery(&self, id: WorkId, reason: RecoveryReason) -> WorkResult<()> {
        for _ in 0..8 {
            let state = self.runtime.engine.store.work(id)?;
            if state.outcome.is_some() || state.recovery.contains(&reason) {
                return Ok(());
            }
            match self.runtime.engine.internal(InternalCommand {
                operation_id: operation(&format!("recovery/{id}/{}/{reason:?}", state.revision)),
                work_id: id,
                expected_revision: state.revision,
                action: InternalAction::RequireRecovery { reason },
            }) {
                Err(WorkError::RevisionConflict { .. }) => continue,
                result => return result.map(|_| ()),
            }
        }
        Err(WorkError::Busy)
    }

    fn prepare(&self, id: WorkId) -> WorkResult<Option<WorkExecutionStart>> {
        let work_gate = self.runtime.intake.named(format!("work/{id}"));
        let initial = {
            let _admit = self
                .runtime
                .intake
                .barrier
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let _work = work_gate.lock().unwrap_or_else(|e| e.into_inner());
            self.runtime.engine.store.work(id)?
        };
        if self.stopping.load(Ordering::Acquire) || !initial.can_run() {
            return Ok(None);
        }
        let spec = self.runtime.engine.store.spec(id, initial.spec_revision)?;
        self.validate_dispatch(&initial, &spec)?;
        let environment = CodingProject::from_resources(&spec.definition.mandate.resources)
            .map(|project| self.runtime.prepare_environment(id, project))
            .transpose()
            .map_err(|e| WorkError::Rejected(e.to_string()))?;
        let _admit = self
            .runtime
            .intake
            .barrier
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let _work = work_gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut work = self.runtime.engine.store.work(id)?;
        if self.stopping.load(Ordering::Acquire)
            || !work.can_run()
            || work.revision != initial.revision
        {
            return Ok(None);
        }
        if work.assignment.is_none() {
            self.runtime.engine.internal(InternalCommand {
                operation_id: operation(&format!("assign/{}/{}", work.work_id, work.revision)),
                work_id: work.work_id,
                expected_revision: work.revision,
                action: InternalAction::Assign {
                    session_id: format!("work-{}-{}", work.work_id, work.cycle_no),
                    environment_id: environment.as_ref().map(|e| e.id.clone()),
                },
            })?;
            work = self.runtime.engine.store.work(work.work_id)?;
        }
        let mut inputs = Vec::new();
        let mut after = None;
        loop {
            let page: Page<WorkInput> = self.runtime.engine.store.page(
                &format!("pending_input/{}/{:020}/", work.work_id, work.cycle_no),
                after.as_deref(),
                50,
            )?;
            for input in page.items {
                if input.cycle_no == work.cycle_no && input.status == InputStatus::Pending {
                    inputs.push(input.sequence);
                }
                if inputs.len() == MAX_ROUND_INPUTS {
                    break;
                }
            }
            after = page.next;
            if after.is_none() || inputs.len() == MAX_ROUND_INPUTS {
                break;
            }
        }
        let continuation = work.current_continuation().map(|cp| format!("Predecessor run {}. Use its durable checkpoint and original history. Read the referenced work source at {}.", cp.run_id, serde_json::to_string(&cp.next_action).expect("record pin"))).unwrap_or_default();
        let run_id = uuid::Uuid::new_v4().to_string();
        let input = self.runtime.engine.reserve_execution(
            &self.runs,
            InternalCommand {
                operation_id: operation(&format!("reserve/{run_id}")),
                work_id: work.work_id,
                expected_revision: work.revision,
                action: InternalAction::ReserveRound {
                    binding: work.binding().expect("assignment"),
                    run_id,
                    inputs,
                },
            },
        )?;
        let mut start = super::tools::assemble(&self.runtime, &input, &spec.definition)
            .and_then(|tools| {
                self.runtime
                    .engine
                    .claim_execution(&self.runs, &self.tools, input.clone(), tools)
            })
            .map_err(|e| {
                if let Err(close) = self.runs.interrupt_unclaimed(&input) {
                    return WorkError::Corrupt(format!(
                        "could not close unstarted reservation: {close}"
                    ));
                }
                WorkError::Rejected(e.to_string())
            })?;
        if let Some(start) = &mut start {
            start.review = Some(super::harness::WorkReview::new(
                self.runtime.clone(),
                &spec.definition,
                environment.as_ref(),
            ));
            start.scope.set_prompt(format!(
                concat!(
                    "You are carrying out one explicitly assigned work. ",
                    "The runtime admitted this round after applying accepted user controls, ",
                    "at control revision {control_revision}. The work is currently not paused ",
                    "or cancelled, and no unanswered question or recovery condition blocks this round. ",
                    "This current control state takes precedence over older pause/wait wording ",
                    "in historical inputs or prior assistant reports. Do not ask for permission ",
                    "merely to continue this admitted round. Ask only for an unresolved substantive ",
                    "task decision. The runtime still checks current authorization, controls, ",
                    "sources and budget before every model or tool dispatch; this explanation ",
                    "does not grant additional authority. ",
                    "Use only the supplied tools and source scope. Read the exact goal, constraints, ",
                    "requirements and every pending input through context.read before claiming it ",
                    "processed. Save artifacts with exact sources before reporting. A normal chat ",
                    "answer does not deliver work. End each round with work_report or work_request_input. ",
                    "Report success ends the round immediately. {environment_guidance} Never request ",
                    "global memory or access outside the following scope. {orchestration} ",
                    "{continuation} Completion policy: {completion:?}. Resources: {resources}. ",
                    "Requirements: {requirements}. Binding: {binding}."
                ),
                environment_guidance = if environment.is_some() {"Use project_list, project_read, project_edit and project_write in your private checkout. If authorized, use shell for validation. Call code_evidence to freeze the final version and copy its report_artifacts entries verbatim for the requirements it satisfies. Evidence must cite pins inside code_evidence, never an outer tool transcript or a project_read envelope."} else {"This is read-only research. Never request shell or file writes."},
                orchestration = self.runtime.graph_guidance(id,work.cycle_no)?,
                continuation = continuation,
                control_revision = input.control_revision,
                completion = spec.definition.completion,
                resources = serde_json::to_string(&spec.definition.mandate.resources)?,
                requirements = serde_json::to_string(&spec.definition.requirements)?,
                binding = serde_json::to_string(&input)?,
            ));
        }
        Ok(start)
    }

    /// A reconciliation command can arrive long after the original slot
    /// disappeared. The same Work settlement validates the pinned proposal,
    /// binding and delivered inputs for both live and recovered attempts.
    pub(crate) async fn reconcile_attempt(
        &self,
        attempt: &crate::harness::ledger::AttemptRecord,
    ) -> anyhow::Result<()> {
        use crate::harness::ledger::{AttemptLedger, AttemptPhase};
        let ledger = AttemptLedger::new(self.runtime.engine.runtime.shared_state());
        let current = ledger
            .current(&attempt.key.run_id)?
            .ok_or_else(|| anyhow::anyhow!("attempt missing"))?;
        anyhow::ensure!(
            current.key == attempt.key && current.phase == attempt.phase,
            "stale_fence"
        );
        let binding = current
            .work
            .ok_or_else(|| anyhow::anyhow!("not a Work attempt"))?;
        let scoped = self.runtime.engine.store.work(binding.work_id)?;
        if scoped.active_run.as_deref() != Some(&attempt.key.run_id) {
            // A later revision or round has already consumed the old outcome.
            return ledger.ack_projection(&current.key);
        }
        let status = match current.phase {
            AttemptPhase::Settled => RunStatus::Completed,
            AttemptPhase::Cancelled => RunStatus::Cancelled,
            AttemptPhase::Failed => RunStatus::Failed,
            _ => anyhow::bail!("attempt is not settled"),
        };
        self.runs
            .project_harness_outcome(
                &current.key.run_id,
                status,
                current.updated_at_ms.max(0) as u64,
                current
                    .report
                    .as_ref()
                    .and_then(|r| r.get("error"))
                    .and_then(|v| v.as_str()),
            )
            .await?;
        self.settle(binding.work_id)?;
        Ok(())
    }

    fn settle(&self, id: WorkId) -> anyhow::Result<()> {
        let ledger =
            crate::harness::ledger::AttemptLedger::new(self.runtime.engine.runtime.shared_state());
        for _ in 0..8 {
            let work = self.runtime.engine.store.work(id)?;
            let Some(run_id) = work.active_run.as_ref() else {
                return Ok(());
            };
            let round: ExecutionRound = self
                .runtime
                .engine
                .store
                .require::<ExecutionRound>(&round_key(id, run_id))?
                .value;
            if matches!(round.status, RoundStatus::Settled { .. }) {
                anyhow::bail!("settled round is still active");
            }
            let attempt = ledger.current(run_id)?;
            if attempt
                .as_ref()
                .is_some_and(|a| !a.phase.is_terminal() || a.handoff.is_some())
            {
                return Ok(());
            }
            let record = self.runs.get_run(run_id)?;
            if record
                .as_ref()
                .is_some_and(|r| r.status == RunStatus::Running)
            {
                return Ok(());
            }
            let proposal = attempt
                .as_ref()
                .filter(|a| {
                    a.phase == crate::harness::ledger::AttemptPhase::Settled
                        && a.work == Some(round.binding)
                        && a.work_report_applicable == Some(true)
                })
                .and_then(|a| a.report.as_ref())
                .and_then(|r| r.get("work_proposal"))
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value::<ReportDraft>(v.clone()))
                .transpose()?;
            if let (Some(outcome), Some(_)) = (&attempt, &proposal) {
                if work.spec_revision == round.spec_revision
                    && work.control_revision == round.control_revision
                    && work.pause.is_none()
                    && work.outcome.is_none()
                    && work.recovery.is_empty()
                {
                    match self.runtime.replay_harness_report(outcome) {
                        Ok(()) => {}
                        Err(e)
                            if matches!(
                                e.downcast_ref::<WorkError>(),
                                Some(WorkError::RevisionConflict { .. })
                            ) =>
                        {
                            continue
                        }
                        Err(e)
                            if matches!(
                                e.downcast_ref::<WorkError>(),
                                Some(WorkError::SourceUnavailable(_))
                            ) =>
                        {
                            self.require_recovery(id, RecoveryReason::SourceUnavailable)?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            let report = self
                .runtime
                .engine
                .store
                .get::<super::model::ReportProposal>(&super::store::report_key(id, run_id))?;
            let mut report_succeeded =
                proposal
                    .as_ref()
                    .zip(report.as_ref())
                    .is_some_and(|(proposal, row)| {
                        row.value.binding == round.binding && row.value.draft == *proposal
                    });
            let mut unknown = false;
            let mut after = None;
            loop {
                let (calls, next) = self.runs.tool_receipts(run_id, after.as_deref())?;
                for call in calls {
                    use crate::tools::types::ToolOutcome;
                    unknown |= !call.terminal
                        || call.outcome.is_none()
                        || call.outcome == Some(ToolOutcome::EffectUnknown);
                    if call.terminal
                        && call.outcome == Some(ToolOutcome::Succeeded)
                        && matches!(
                            call.name.as_str(),
                            "work_report" | "work_request_input" | "work_graph" | "delegate"
                        )
                    {
                        if let Some(report) = &report {
                            report_succeeded |= self.runtime.context.matches_receipt(
                                &format!("tool/{run_id}/{}/body", call.id),
                                &report.value.draft.report,
                            )?;
                        }
                    }
                }
                after = next;
                if after.is_none() {
                    break;
                }
            }
            if unknown
                && work.outcome.is_none()
                && !work.recovery.contains(&RecoveryReason::UnknownEffects)
            {
                self.require_recovery(id, RecoveryReason::UnknownEffects)?;
                continue;
            }
            let outcome = match record.as_ref().map(|r| r.status) {
                Some(RunStatus::Interrupted)
                    if work.conditional_restart && !unknown && report_succeeded =>
                {
                    RoundOutcome::Succeeded
                }
                // Cancellation commits the business outcome before the last effect settles.
                // Close its active round and retain uncertainty without trying to resume it.
                _ if unknown && work.outcome.is_some() => RoundOutcome::EffectUnknown,
                Some(RunStatus::Completed)
                    if !unknown && (report.is_none() || report_succeeded) =>
                {
                    RoundOutcome::Succeeded
                }
                Some(RunStatus::Completed) => RoundOutcome::Interrupted,
                Some(RunStatus::Failed) => RoundOutcome::Failed,
                _ => RoundOutcome::Interrupted,
            };
            match self.runtime.engine.internal(InternalCommand {
                operation_id: operation(&format!("settle/{run_id}/{}", work.revision)),
                work_id: id,
                expected_revision: work.revision,
                action: InternalAction::FinishRound {
                    binding: round.binding,
                    run_id: run_id.clone(),
                    outcome,
                },
            }) {
                Err(WorkError::RevisionConflict { .. }) => continue,
                result => {
                    result?;
                    if let Some(attempt) = &attempt {
                        ledger.ack_projection(&attempt.key)?;
                    }
                    self.runtime.wake.notify_one();
                    return Ok(());
                }
            }
        }
        Err(WorkError::Busy.into())
    }
}

fn start_failure(error: &WorkError) -> WorkResult<RecoveryReason> {
    Ok(match error {
        WorkError::Unauthorized | WorkError::FeatureUnavailable => RecoveryReason::AuthorityChanged,
        WorkError::BudgetExhausted => RecoveryReason::BudgetExhausted,
        WorkError::UsageUncertain => RecoveryReason::UsageUncertain,
        WorkError::SourceUnavailable(_) => RecoveryReason::SourceUnavailable,
        WorkError::Storage(_)
        | WorkError::Corrupt(_)
        | WorkError::CommitUnknown { .. }
        | WorkError::UnsupportedSchema(_) => return Err(WorkError::Corrupt(error.to_string())),
        _ => RecoveryReason::EnvironmentChanged,
    })
}
mod restart;
mod slots;
