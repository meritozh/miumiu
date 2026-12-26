//! One owner for bounded execution slots. Durable indices select work; wakeups only
//! reduce latency. No restored identity grants a right to replay execution.
use super::{
    context::operation,
    environment::{resolve_coding_project},
    execution::WorkExecutionStart,
    graphs::AnsweredStep,
    model::{Assignment, ExecutionRound, ReportProposal, RoundStatus, WorkState},
    store::{report_key, round_key},
    transition::report_sources,
    *,
};
use crate::{
    harness::{
        ledger::{AttemptRecord, ControlStatus},
        AttemptCoordinator,
    },
    runtime::{
        chat_runtime::SessionRuntime,
        run::RunEngine,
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
    /// The harness its rounds' attempts run through, whose ledger settles
    /// its rounds, and through which it closes the attempts of the steps
    /// the owner answered for (`release_answered_steps`).
    harness: Arc<AttemptCoordinator>,
    intake: std::sync::OnceLock<Arc<super::intake::WorkIntake>>,
    /// The Works whose rounds the start settled from their graphs, for the
    /// intake to hear of once attached (`attach_intake`).
    settled_at_start: std::sync::Mutex<Vec<WorkId>>,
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
        harness: Arc<AttemptCoordinator>,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!((1..=4).contains(&max_active), "invalid work slot count");
        let driver = Arc::new(Self {
            runtime,
            max_active,
            graph_recovered,
            runs,
            sessions,
            tools,
            harness,
            intake: std::sync::OnceLock::new(),
            settled_at_start: Default::default(),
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

    /// Attaches the front intake, which keeps each Work's topic in step
    /// with the Work, and tells it of the Works whose rounds the start
    /// settled from their graphs: the question or recovery each now waits
    /// on reaches its topic, as a settled slot's does.
    pub(crate) async fn attach_intake(&self, intake: Arc<super::intake::WorkIntake>) {
        let _ = self.intake.set(intake);
        let settled = std::mem::take(&mut *self.settled_at_start.lock().unwrap_or_else(|e| e.into_inner()));
        for work_id in settled {
            self.notify_attention_return(work_id).await;
        }
    }

    async fn notify_attention_return(&self, work_id: WorkId) {
        let Some(intake) = self.intake.get() else {
            return;
        };
        let sessions = self.sessions.clone();
        if let Err(error) = intake
            .notify_work_state_with(work_id, move |session_id| async move {
                sessions
                    .get_session(&session_id)
                    .await
                    .is_some_and(|s| s.is_busy())
            })
            .await
        {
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
                        self.runtime.require_recovery(work.work_id, RecoveryReason::AwaitingResume)?;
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

    /// Startup: the round attempts cut off in their Work graph calls are
    /// reconciled from their graphs first (the start recovers graphs before
    /// it starts the driver; a graph it left running cannot tell), so their
    /// rounds settle below as reconciled ones; then every decided round
    /// attempt's outcome settles its round, and the ready Works are checked.
    async fn recover(&self) -> anyhow::Result<()> {
        let settled = self
            .runtime
            .settle_graph_calls_at_restart(self.harness.ledger(), &self.sessions.context())
            .await?;
        *self.settled_at_start.lock().unwrap_or_else(|e| e.into_inner()) = settled;
        for record in self
            .harness
            .ledger()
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
                    if self
                        .harness
                        .ledger()
                        .current(run_id)?
                        .is_some_and(|a| !a.phase.is_terminal() || a.handoff.is_some())
                    {
                        continue;
                    }
                }
                self.runtime.settle_round(self.harness.ledger(), work.work_id)?;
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
                self.runtime.claim_execution(
                    &self.runs,
                    &self.tools,
                    input.clone(),
                    tools,
                    environment.as_ref(),
                )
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

    /// Settles the round a decided attempt belongs to (see
    /// [`WorkRuntime::reconcile_attempt`]) and then ends the attempt's turn
    /// when its round took the outcome.
    pub(crate) async fn reconcile_attempt(
        &self,
        attempt: &crate::harness::ledger::AttemptRecord,
    ) -> anyhow::Result<()> {
        if self.runtime.reconcile_attempt(self.harness.ledger(), attempt).await? {
            self.sessions
                .context()
                .close_ended_turn(&attempt.session_id, &attempt.key.run_id)
                .await?;
        }
        Ok(())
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
        driver.runtime.settle_round(driver.harness.ledger(), id)?;
        driver.notify_attention_return(id).await;
        outcome
    }
    async fn shutdown(&mut self, driver: &WorkDriver) -> anyhow::Result<()> {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        let mut result = Ok(());
        for (_, (id, tracker)) in self.owners.drain() {
            tracker.wait().await;
            if let Err(error) = driver.runtime.settle_round(driver.harness.ledger(), id) {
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
                self.runtime.require_recovery(id, reason)?;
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
                let _ = self.runtime.require_recovery(*id, RecoveryReason::AwaitingResume);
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
                if let Some(work) = self.select(ordinary_turn, slots).await? {
                    ordinary_turn = work.answer_priority;
                    slots.start(self.clone(), work.work_id);
                    continue;
                }
            } else if !stopping {
                self.clear_steps_while_full(slots).await?;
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
                            driver.sessions.default_features(),
                            after.as_deref(),
                            running_since_ms,
                        )?)
                    }).await?;
                }
            }
        }
    }

    async fn select(&self, ordinary_turn: bool, slots: &Slots) -> WorkResult<Option<WorkState>> {
        for priority in [!ordinary_turn, ordinary_turn] {
            let mut after = None;
            loop {
                let page = self.runtime.store.ready(after.as_deref(), 8)?;
                for work in page.items {
                    if work.answer_priority == priority
                        && !slots.contains(work.work_id)
                        && self.session_free(&work).await?
                        && self.steps_clear(&work).await?
                    {
                        return Ok(Some(work));
                    }
                }
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
        }
        Ok(None)
    }

    /// Clears the delegated steps of each ready Work no slot runs while
    /// every slot runs a round (`steps_clear`): releasing a step the owner
    /// answered for and asking about one in doubt need no slot, and a
    /// question that waited for one would wait as long as the slots' rounds
    /// run, or past a restart, which leaves a ready Work whose graph waits
    /// with no resume point at `EnvironmentChanged`. The session's open turn
    /// does not hold them back either. Made again at each pass while the
    /// slots stay full, so a release that keeps failing is logged each time
    /// until a slot frees and its round is refused visibly.
    async fn clear_steps_while_full(&self, slots: &Slots) -> WorkResult<()> {
        let mut after = None;
        loop {
            let page = self.runtime.store.ready(after.as_deref(), 8)?;
            for work in page.items.iter().filter(|work| !slots.contains(work.work_id)) {
                self.steps_clear(work).await?;
            }
            after = page.next;
            if after.is_none() {
                return Ok(());
            }
        }
    }

    /// Whether the ready `work`'s delegated steps leave its next round free
    /// to open: the attempts of the steps the owner answered for are
    /// released first (`release_answered_steps`), then a step still in doubt
    /// is asked about instead of opening the round (`ask_steps_in_doubt`).
    async fn steps_clear(&self, work: &WorkState) -> WorkResult<bool> {
        Ok(self.release_answered_steps(work).await? && self.ask_steps_in_doubt(work).await)
    }

    /// Whether the next round of the ready `work` can open its turn in the
    /// Work's session, which holds one open turn at a time. A round whose
    /// outcome came after its call returned (a reconciliation, an
    /// observation, the projection retry) is settled before its turn
    /// closes, and that close can fail, so the session of a ready Work may
    /// still hold its last round's turn. A turn whose run has ended closes
    /// here, as its settlement closes it (`close_ended_turn`, which leaves a
    /// turn whose outcome is not yet acknowledged); one still open after
    /// that keeps the Work waiting for a later pass: the settlement that
    /// acknowledges the outcome wakes the driver, which also looks again
    /// every few seconds.
    async fn session_free(&self, work: &WorkState) -> WorkResult<bool> {
        let Some(binding) = work.binding() else {
            return Ok(true);
        };
        let assignment = self.runtime.store.require::<Assignment>(&format!(
            "work/{}/assignment/{}",
            work.work_id, binding.assignment_id
        ))?;
        let context = self.sessions.context();
        let session = assignment.session_id.as_str();
        let free = async {
            for run in context.open_runs(session).await? {
                context.close_ended_turn(session, &run).await?;
            }
            anyhow::Ok(context.open_runs(session).await?.is_empty())
        };
        Ok(free.await.unwrap_or_else(|error| {
            tracing::warn!(work_id = %work.work_id, %error, "the Work's session still holds a turn; its next round waits");
            false
        }))
    }

    /// Closes the attempts of the ready `work`'s delegated steps whose
    /// owner answered whether they happened, before its next round opens
    /// (O11). A step in doubt leaves its own attempt awaiting
    /// reconciliation, holding the Work's checkout, where the next round
    /// would be refused (`workspace_busy`); the owner's answer to Work's
    /// question closes it too, as `work`'s reconciliation, not the owner's
    /// own. An attempt the owner reconciled first keeps the owner's record.
    /// Read from Work's own questions each time, so a release a crash or
    /// stop cut off is made on a later pass, at a start too. Only the read
    /// of those questions fails the pass; a step whose graph, attempt or
    /// control fails is logged and left, never stopping the scheduler, and
    /// the round goes on, to be refused visibly if the checkout is still
    /// held. Whether the round may open now: not while a step's attempt
    /// changed under its release (`ScopeChanged`), which a later pass
    /// makes again.
    async fn release_answered_steps(&self, work: &WorkState) -> WorkResult<bool> {
        for step in self.runtime.answered_steps(work.work_id)? {
            match self.release_step(work.work_id, &step).await {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(error) => tracing::warn!(
                    work_id = %work.work_id,
                    execution_id = %step.decision.execution_id,
                    %error,
                    "the owner answered for a delegated step whose attempt still awaits reconciliation"
                ),
            }
        }
        Ok(true)
    }

    /// Asks the owner, before the ready `work`'s next round opens, about a
    /// delegated step in doubt that its graph waits on while the step's own
    /// attempt still awaits reconciliation, holding the Work's checkout,
    /// where the round would be refused (`workspace_busy`) before its model
    /// call, so it could never resume the graph and ask. The round's
    /// question about the step is held when a pause or a stop cut the round
    /// off (`FinishRound` applies no report then), and gone when a revision
    /// superseded it; either way the Work has none. The decision becomes
    /// the Work's question, as the round's would have, its topic hears of
    /// it, and the owner's answer then closes the step's attempt
    /// (`release_answered_steps`). Read from the graphs and the ledger each
    /// time; nothing here fails the pass: a read or a refused question is
    /// logged and the round goes on, to be refused visibly. Whether the
    /// round may open now: not once a question is asked, nor while the
    /// Work changed since it was read, which a later pass sees again.
    async fn ask_steps_in_doubt(&self, work: &WorkState) -> bool {
        let steps = match self.runtime.steps_in_doubt(work) {
            Ok(steps) => steps,
            Err(error) => {
                tracing::warn!(work_id = %work.work_id, %error, "could not read the Work's graphs for a step in doubt");
                return true;
            }
        };
        for step in steps {
            let execution_id = step.decision.execution_id.clone();
            let waiting = self
                .harness
                .ledger()
                .current(&step.call.run)
                .map(|a| a.is_some_and(|a| a.awaits_reconciliation()));
            let asked = match waiting {
                Ok(true) => self.runtime.ask_step(work, step),
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(work_id = %work.work_id, %execution_id, %error, "could not read the attempt of a step in doubt");
                    continue;
                }
            };
            match asked {
                Ok(_) => {
                    self.notify_attention_return(work.work_id).await;
                    return false;
                }
                Err(WorkError::RevisionConflict { .. }) => return false,
                Err(error) => tracing::warn!(work_id = %work.work_id, %execution_id, %error, "could not ask about a step in doubt"),
            }
        }
        true
    }

    /// Closes the attempt of the answered `step` of the Work `work`, when
    /// it made one that still awaits reconciliation: `Interrupted`, by
    /// `work`, each action it awaits ended as the owner's answer says,
    /// sent through the harness, which projects it (the step's turn closes,
    /// its run ends Interrupted). False when the attempt changed in
    /// between; errs while it still awaits reconciliation after a refusal
    /// or failure.
    async fn release_step(&self, work: WorkId, step: &AnsweredStep) -> anyhow::Result<bool> {
        let Some(call) = self.runtime.step_call(step)? else {
            return Ok(true);
        };
        let ledger = self.harness.ledger();
        let waiting = || -> anyhow::Result<Option<AttemptRecord>> {
            Ok(ledger.current(&call.run)?.filter(AttemptRecord::awaits_reconciliation))
        };
        let Some(attempt) = waiting()? else {
            return Ok(true);
        };
        let ends = attempt.pending_actions.iter().map(|action| step.end(action)).collect();
        let decided = async {
            let command = ledger
                .reconcile_from_ends(&self.sessions.context(), &attempt, ends, step.evidence(work), "work")
                .await?;
            self.harness.control(&attempt.key, &command).await
        }
        .await;
        let refused = match decided {
            Ok(receipt) if receipt.status == ControlStatus::Accepted => return Ok(true),
            Ok(receipt) if receipt.status == ControlStatus::ScopeChanged => return Ok(false),
            Ok(receipt) => anyhow::anyhow!("its reconciliation was {:?}", receipt.status),
            Err(error) => error,
        };
        // Decided all the same (by the owner meanwhile, or before a failed
        // projection, which the projection retry finishes): nothing holds
        // the checkout.
        if waiting()?.is_none() {
            return Ok(true);
        }
        Err(refused.context(format!("child run {} still awaits reconciliation", call.run)))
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
            Ok(Some(reason)) => self.runtime.require_recovery(id, reason),
            Err(e) => self.runtime.require_recovery(id, start_failure(&e)?),
        }
    }

    fn reconcile_ready(
        &self,
        work: &WorkState,
        spec: &WorkSpec,
    ) -> WorkResult<Option<RecoveryReason>> {
        let id = work.work_id;
        self.validate_dispatch(work, spec)?;
        // Only a graph that has not ended can still be driven on: one that
        // ended needs neither graph recovery nor a continuation.
        let graphs = self.runtime.active_children(id, work.cycle_no)?;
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
                env.ensure_ready(self.runtime.sandbox())
                    .and_then(|()| env.check_confirmed(self.runtime.sandbox()))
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
