//! One owner for bounded execution slots. Durable indices select work; wakeups only
//! reduce latency. No restored identity grants a right to replay execution.
use super::{
    context::operation,
    environment::{resolve_coding_project},
    execution::WorkExecutionStart,
    model::{Assignment, ExecutionRound, ReportProposal, RoundStatus, WorkState},
    store::{report_key, round_key},
    transition::report_sources,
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
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::Mutex,
    task::{Id, JoinError, JoinHandle, JoinSet},
};
use tokio_util::task::TaskTracker;

pub(crate) struct WorkDriver {
    runtime: Arc<WorkRuntime>,
    runs: Arc<RunEngine>,
    sessions: Arc<SessionRuntime>,
    tools: Arc<ToolRegistry>,
    intake: std::sync::OnceLock<Arc<super::intake::WorkIntake>>,
    max_active: usize,
    graph_recovered: bool,
    stopping: AtomicBool,
    force_stop: AtomicBool,
    task: Mutex<Option<JoinHandle<anyhow::Result<()>>>>,
}

impl WorkDriver {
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
            intake: std::sync::OnceLock::new(),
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

    pub(crate) fn attach_intake(&self, intake: Arc<super::intake::WorkIntake>) {
        let _ = self.intake.set(intake);
    }

    async fn notify_attention_return(&self, work_id: WorkId) {
        let Some(intake) = self.intake.get() else {
            return;
        };
        let session_busy = match self
            .runtime
            .store
            .state
            .get(super::intake::DIALOGUE_NS, format!("origin/{work_id}"))
        {
            Ok(Some(entry)) => match entry.value.get("session_id").and_then(|v| v.as_str()) {
                Some(session_id) => self
                    .sessions
                    .get_session(session_id)
                    .await
                    .is_some_and(|s| s.is_busy()),
                None => false,
            },
            _ => false,
        };
        if let Err(error) = intake.notify_work_state(work_id, session_busy).await {
            tracing::warn!(%work_id, %error, "failed to deliver work attention return notice");
        }
    }

    pub async fn stop(&self, timeout: Duration) -> anyhow::Result<()> {
        self.stopping.store(true, Ordering::Release);
        self.runtime.close_admission();
        let recovery = (|| -> WorkResult<()> {
            let mut after = None;
            loop {
                let page = self.runtime.store.unfinished(after.as_deref(), 50)?;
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
        let ledger =
            crate::harness::ledger::AttemptLedger::new(self.runtime.runtime.shared_state());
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
            let page = self.runtime.store.unfinished(after.as_deref(), 50)?;
            for work in page.items {
                if let Some(run_id) = work.active_run.as_ref() {
                    if ledger
                        .current(run_id)?
                        .is_some_and(|a| !a.phase.is_terminal() || a.handoff.is_some())
                    {
                        continue;
                    }
                }
                self.settle(work.work_id)?;
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        self.visit_ready(|w| self.recover_ready(w))?;
        Ok(())
    }

    fn visit_ready(&self, mut check: impl FnMut(WorkState) -> WorkResult<()>) -> WorkResult<()> {
        let mut after = None;
        loop {
            let page = self.runtime.store.ready(after.as_deref(), 50)?;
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
            let state = self.runtime.store.work(id)?;
            if state.outcome.is_some() || state.recovery.contains(&reason) {
                return Ok(());
            }
            match self.runtime.internal(
                id,
                state.revision,
                operation(&format!("recovery/{id}/{}/{reason:?}", state.revision)),
                InternalAction::RequireRecovery { reason },
            ) {
                Err(WorkError::RevisionConflict { .. }) => continue,
                result => return result.map(|_| ()),
            }
        }
        Err(WorkError::Busy)
    }

    fn prepare(&self, id: WorkId) -> WorkResult<Option<WorkExecutionStart>> {
        let work_gate = self.runtime.prepare_gate(id);
        let initial = {
            let _admit = self
                .runtime
                .barrier
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let _work = work_gate.lock().unwrap_or_else(|e| e.into_inner());
            self.runtime.store.work(id)?
        };
        if self.stopping.load(Ordering::Acquire) || !initial.can_run() {
            return Ok(None);
        }
        let spec = self.runtime.store.spec(id, initial.spec_revision)?;
        self.validate_dispatch(&initial, &spec)?;
        let environment = CodingProject::from_resources(&spec.definition.mandate.resources)
            .map(|project| self.runtime.prepare_environment(id, project))
            .transpose()
            .map_err(|e| WorkError::Rejected(e.to_string()))?;
        let _admit = self
            .runtime
            .barrier
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let _work = work_gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut work = self.runtime.store.work(id)?;
        if self.stopping.load(Ordering::Acquire)
            || !work.can_run()
            || work.revision != initial.revision
        {
            return Ok(None);
        }
        if work.assignment.is_none() {
            self.runtime.internal(
                work.work_id,
                work.revision,
                operation(&format!("assign/{}/{}", work.work_id, work.revision)),
                InternalAction::Assign {
                    session_id: format!("work-{}-{}", work.work_id, work.cycle_no),
                    environment_id: environment.as_ref().map(|e| e.id.clone()),
                },
            )?;
            work = self.runtime.store.work(work.work_id)?;
        }
        let mut inputs = Vec::new();
        let mut after = None;
        loop {
            let page: Page<WorkInput> = self.runtime.store.page(
                &format!("work/{}/input/", work.work_id),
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
        let continuation = work
            .current_continuation()
            .map(|cp| {
                if cp.next_action.is_empty() {
                    format!(
                        "Predecessor run {}. Use its durable checkpoint and original history.",
                        cp.run_id
                    )
                } else {
                    format!(
                        "Predecessor run {}. Use its durable checkpoint and original history. Next action: {}",
                        cp.run_id, cp.next_action
                    )
                }
            })
            .unwrap_or_default();
        let run_id = uuid::Uuid::new_v4().to_string();
        let input = self.runtime.reserve_execution(
            &self.runs,
            work.work_id,
            work.revision,
            operation(&format!("reserve/{run_id}")),
            InternalAction::ReserveRound {
                binding: work.binding().expect("assignment"),
                run_id,
                inputs,
            },
        )?;
        let mut start = super::tools::assemble(&self.runtime, &input, &spec.definition)
            .and_then(|tools| {
                self.runtime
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
        let ledger = AttemptLedger::new(self.runtime.runtime.shared_state());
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
        let scoped = self.runtime.store.work(binding.work_id)?;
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
                    .and_then(|r| r.error.as_deref()),
            )
            .await?;
        self.settle(binding.work_id)?;
        Ok(())
    }

    fn settle(&self, id: WorkId) -> anyhow::Result<()> {
        let ledger =
            crate::harness::ledger::AttemptLedger::new(self.runtime.runtime.shared_state());
        for _ in 0..8 {
            let work = self.runtime.store.work(id)?;
            let Some(run_id) = work.active_run.as_ref() else {
                return Ok(());
            };
            let round: ExecutionRound = self
                .runtime
                .store
                .require(&round_key(id, run_id))?;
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
                .and_then(|r| r.work_proposal.as_ref());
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
                .store
                .get::<super::model::ReportProposal>(&super::store::report_key(id, run_id))?;
            let mut report_succeeded =
                proposal
                    .as_ref()
                    .zip(report.as_ref())
                    .is_some_and(|(proposal, row)| {
                        row.binding == round.binding && row.draft == **proposal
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
                                &report.draft.report,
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
                Some(RunStatus::Interrupted) if !unknown && report_succeeded => {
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
            match self.runtime.internal(
                id,
                work.revision,
                operation(&format!("settle/{run_id}/{}", work.revision)),
                InternalAction::FinishRound {
                    binding: round.binding,
                    run_id: run_id.clone(),
                    outcome,
                },
            ) {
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
#[derive(Default)]
struct Slots {
    tasks: JoinSet<anyhow::Result<()>>,
    owners: HashMap<Id, (WorkId, TaskTracker)>,
}
impl Slots {
    fn contains(&self, id: WorkId) -> bool {
        self.owners.values().any(|(work, _)| *work == id)
    }
    fn start(&mut self, driver: Arc<WorkDriver>, id: WorkId) {
        let tracker = TaskTracker::new();
        tracker.close();
        let jobs = tracker.clone();
        let handle = self.tasks.spawn(async move {
            let result =
                crate::runtime::blocking::in_round(jobs.clone(), driver.execute_one(id)).await;
            jobs.wait().await;
            result
        });
        self.owners.insert(handle.id(), (id, tracker));
    }
    async fn finish(
        &mut self,
        driver: &WorkDriver,
        result: Result<(Id, anyhow::Result<()>), JoinError>,
    ) -> anyhow::Result<()> {
        let (task, outcome) = match result {
            Ok(v) => v,
            Err(e) => (e.id(), Err(e.into())),
        };
        let (id, tracker) = self.owners.remove(&task).expect("joined owned work");
        tracker.wait().await;
        driver.settle(id)?;
        driver.notify_attention_return(id).await;
        outcome
    }
    async fn shutdown(&mut self, driver: &WorkDriver) -> anyhow::Result<()> {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        let mut result = Ok(());
        for (_, (id, tracker)) in self.owners.drain() {
            tracker.wait().await;
            if let Err(error) = driver.settle(id) {
                result = Err(error);
            }
        }
        result
    }
}

impl WorkDriver {
    async fn execute_one(self: Arc<Self>, id: WorkId) -> anyhow::Result<()> {
        let owner = self.clone();
        let prepared = self.runtime.blocking(move || Ok(owner.prepare(id))).await?;
        match prepared {
            Ok(Some(start)) => {
                if let Err(error) = self.sessions.run_work(start).await {
                    tracing::warn!(%id,%error,"work execution failed");
                }
            }
            Ok(None) | Err(WorkError::RevisionConflict { .. } | WorkError::StaleExecution) => {}
            Err(error) => {
                let reason = start_failure(&error)?;
                tracing::warn!(%id,%error,"could not start work");
                self.require_recovery(id, reason)?;
            }
        }
        Ok(())
    }

    pub(super) async fn run(self: Arc<Self>) -> anyhow::Result<()> {
        let mut slots = Slots::default();
        let outcome = self.schedule(&mut slots).await;
        self.runtime.close_admission();
        if let Err(error) = &outcome {
            tracing::error!(%error,"work scheduling stopped; closing active leases");
            self.stopping.store(true, Ordering::Release);
            for (id, _) in slots.owners.values() {
                let _ = self.require_recovery(*id, RecoveryReason::AwaitingResume);
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while slots.tasks.join_next().await.is_some() {}
            })
            .await;
        }
        let cleanup = slots.shutdown(&self).await;
        self.runtime.quiesce().await;
        self.sessions.drain_execution_storage().await;
        outcome.and(cleanup)
    }

    async fn schedule(self: &Arc<Self>, slots: &mut Slots) -> anyhow::Result<()> {
        let mut ordinary_turn = false;
        let mut goal_cursor = None;
        let running_since_ms = crate::work::runtime::now_ms();
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let stopping = self.stopping.load(Ordering::Acquire);
            if self.force_stop.load(Ordering::Acquire) || stopping && slots.owners.is_empty() {
                return Ok(());
            }
            if !stopping && slots.owners.len() < self.max_active {
                if let Some(work) = self.select(ordinary_turn, slots)? {
                    ordinary_turn = work.answer_priority;
                    slots.start(self.clone(), work.work_id);
                    continue;
                }
            }
            tokio::select! {
                Some(result) = slots.tasks.join_next_with_id(), if !slots.owners.is_empty() => {
                    slots.finish(self, result).await?;
                }
                _ = self.runtime.wake.notified() => {}
                _ = interval.tick(), if !stopping => {
                    let driver = self.clone();
                    let after = goal_cursor.take();
                    goal_cursor = self.runtime.blocking(move || {
                        if driver.stopping.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        Ok(driver.runtime.deliver_due_goals(
                            driver.sessions.default_session().feature_snapshot(),
                            after.as_deref(),
                            running_since_ms,
                        )?)
                    }).await?;
                }
            }
        }
    }

    fn select(&self, ordinary_turn: bool, slots: &Slots) -> WorkResult<Option<WorkState>> {
        for priority in [!ordinary_turn, ordinary_turn] {
            let mut after = None;
            loop {
                let page = self.runtime.store.ready(after.as_deref(), 8)?;
                if let Some(work) = page
                    .items
                    .into_iter()
                    .find(|w| w.answer_priority == priority && !slots.contains(w.work_id))
                {
                    return Ok(Some(work));
                }
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
        }
        Ok(None)
    }

    fn validate_dispatch(&self, work: &WorkState, spec: &WorkSpec) -> WorkResult<()> {
        let mandate = &spec.definition.mandate;
        if let Some(host) = &self.runtime.host_features {
            mandate
                .features
                .ensure_attenuates(host)
                .map_err(|_| WorkError::Unauthorized)?;
        }
        super::usage::check_block(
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

    fn recover_ready(&self, work: WorkState) -> WorkResult<()> {
        let id = work.work_id;
        let spec = self.runtime.store.spec(id, work.spec_revision)?;
        match self.reconcile_ready(&work, &spec) {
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
            resolve_coding_project(&mut resolved, self.runtime.sandbox())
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
            .require::<Assignment>(&format!("work/{id}/assignment/{}", binding.assignment_id))?;
        let session_owner = self
            .runs
            .work_session_owner(&assignment.session_id)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        if assignment.binding != binding
            || assignment.feature_digest != spec.definition.mandate.features.digest
            || assignment.environment_id != env.as_ref().map(|e| e.id.clone())
            || session_owner.is_some_and(|owner| owner != id)
        {
            return Ok(Some(RecoveryReason::EnvironmentChanged));
        }
        if let Some(cp) = &work.continuation {
            if cp.spec_revision != work.spec_revision
                || cp.control_revision != work.control_revision
                || cp.binding != binding
            {
                return Ok(Some(RecoveryReason::CheckpointUnproven));
            }
            if session_owner != Some(id) {
                return Ok(Some(RecoveryReason::EnvironmentChanged));
            }
            let round = self
                .runtime
                .store
                .require::<ExecutionRound>(&round_key(id, &cp.run_id))?;
            let report = self
                .runtime
                .store
                .require::<ReportProposal>(&report_key(id, &cp.run_id))?;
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
        } else if !graphs.is_empty() {
            return Ok(Some(RecoveryReason::EnvironmentChanged));
        }
        if self
            .runtime
            .store
            .has_external_write(work.work_id, work.cycle_no)?
        {
            return Ok(Some(RecoveryReason::CheckpointUnproven));
        }
        Ok(None)
    }
}
