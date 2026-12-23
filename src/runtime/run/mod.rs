//! Host projection and durable run, step and work reservation lifecycle over RuntimeStore.
use std::sync::Arc;

use serde::{de::DeserializeOwned, Serialize};

use crate::runtime::store::RuntimeStore;

mod reserved;
pub use reserved::{ReservedRunCommit, ReservedStart};

pub use miumiu_contracts::run::*;
pub use miumiu_core::{RunContext, RunKind, RunPhase};

/// Why a run or step stopped without completing. The code that observed the stop
/// decides it; it is never parsed from error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    Cancelled,
    Failed,
}

impl StopCause {
    fn status(self) -> RunStatus {
        match self {
            Self::Cancelled => RunStatus::Cancelled,
            Self::Failed => RunStatus::Failed,
        }
    }
}

const NS_RUNS: &str = "runtime.runs";
const NS_RUN_STEPS: &str = "runtime.run_steps";
const NS_AGENT_PROGRESS: &str = "runtime.agent_progress";
const RUN_SCHEMA_VERSION: u32 = 2;

#[derive(Clone)]
pub struct RunEngine {
    store: Arc<RuntimeStore>,
}

impl RunEngine {
    pub fn new(store: Arc<RuntimeStore>) -> Self {
        Self { store }
    }

    fn state(&self) -> &mmdb::StateStore {
        self.store.state()
    }

    fn put_state<T: Serialize>(&self, ns: &str, key: &[u8], record: &T) -> anyhow::Result<()> {
        self.state().put(ns, key, serde_json::to_value(record)?)?;
        Ok(())
    }

    fn get_state<T: DeserializeOwned>(&self, ns: &str, key: &[u8]) -> anyhow::Result<Option<T>> {
        self.state()
            .get(ns, key)?
            .map(|e| serde_json::from_value(e.value))
            .transpose()
            .map_err(Into::into)
    }

    fn scan_state_prefix<T: DeserializeOwned>(&self, ns: &str, prefix: &[u8]) -> anyhow::Result<Vec<T>> {
        self.state()
            .scan_prefix(ns, prefix, usize::MAX)?
            .into_iter()
            .map(|row| Ok(serde_json::from_value(row.value)?))
            .collect()
    }

    pub async fn begin(&self, context: RunContext) -> anyhow::Result<RunGuard> {
        anyhow::ensure!(
            context.work.is_none() && context.kind != RunKind::Work,
            "work runs require a durable reservation and execution authority"
        );
        self.store.claim_chat_session(&context.session_id)?;
        anyhow::ensure!(
            self.get_run(&context.run_id)?.is_none_or(|r| r.work.is_none()),
            "ordinary run cannot replace a work run"
        );
        let record = initial_record(&context);
        self.put_run(&record)?;
        Ok(RunGuard {
            engine: self.clone(),
            context,
            record,
            active_step: None,
            next_step_id: 1,
            finalized: false,
        })
    }

    /// Begins the run of an agent call in its child session. A child run's id
    /// follows from its call, so it is begun once: the same call made again,
    /// or made by another caller at the same time, finds the run already
    /// begun and gets `None`, its record left as the call that began it
    /// keeps it.
    pub async fn begin_child(&self, context: RunContext) -> anyhow::Result<Option<RunGuard>> {
        anyhow::ensure!(
            context.work.is_none() && context.kind == RunKind::Subagent,
            "a child run is a subagent run outside any Work"
        );
        let child = self
            .store
            .child_of(&context.session_id)?
            .ok_or_else(|| anyhow::anyhow!("session '{}' is no child session", context.session_id))?;
        anyhow::ensure!(
            context.parent_run_id.as_deref() == Some(child.parent_run.as_str()),
            "a child run runs under the run that made its call"
        );
        let record = initial_record(&context);
        let begun = self.state().apply(
            NS_RUNS,
            vec![mmdb::StateMutation::Put {
                key: record.run_id.as_bytes().to_vec(),
                value: serde_json::to_value(&record)?,
                expected_revision: Some(0),
            }],
        );
        match begun {
            Ok(()) => {}
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        Ok(Some(RunGuard {
            engine: self.clone(),
            context,
            record,
            active_step: None,
            next_step_id: 1,
            finalized: false,
        }))
    }

    pub fn get_run(&self, run_id: &str) -> anyhow::Result<Option<RunRecord>> {
        self.get_state(NS_RUNS, run_id.as_bytes())
    }

    pub fn list_runs(&self, limit: usize) -> anyhow::Result<Vec<RunRecord>> {
        let mut runs = self.scan_state_prefix::<RunRecord>(NS_RUNS, &[])?;
        runs.sort_by_key(|run| std::cmp::Reverse(run.started_at_ts));
        runs.truncate(limit);
        Ok(runs)
    }

    /// Drops the run records of a purged session, with their steps and
    /// progress: their errors may quote what the session said.
    pub(crate) fn forget_session(&self, session: &str) -> anyhow::Result<()> {
        use mmdb::{NamespacedStateMutation, StateMutation};
        let delete = |ns: &str, key: Vec<u8>| NamespacedStateMutation::new(ns, StateMutation::Delete { key, expected_revision: None });
        let mut deletes = Vec::new();
        for run in self.scan_state_prefix::<RunRecord>(NS_RUNS, &[])? {
            if run.session_id != session {
                continue;
            }
            for step in self.list_steps(&run.run_id)?.into_iter().filter(|step| step.run_id == run.run_id) {
                deletes.push(delete(NS_RUN_STEPS, format!("{}:{:020}", step.run_id, step.step_id).into_bytes()));
            }
            if self.get_agent_progress(&run.run_id)?.is_some() {
                deletes.push(delete(NS_AGENT_PROGRESS, run.run_id.clone().into_bytes()));
            }
            deletes.push(delete(NS_RUNS, run.run_id.into_bytes()));
        }
        if !deletes.is_empty() {
            self.state().apply_namespaced(deletes)?;
        }
        Ok(())
    }

    pub fn list_steps(&self, run_id: &str) -> anyhow::Result<Vec<StepRecord>> {
        let mut steps = self.scan_state_prefix::<StepRecord>(NS_RUN_STEPS, format!("{run_id}:").as_bytes())?;
        steps.sort_by_key(|step| step.step_id);
        Ok(steps)
    }

    pub fn record_agent_progress(
        &self,
        run_id: &str,
        epoch: u64,
        model_iterations: u64,
        compacted_messages: u64,
        usage: &miumiu_contracts::llm::TokenUsage,
    ) -> anyhow::Result<()> {
        self.put_state(
            NS_AGENT_PROGRESS,
            run_id.as_bytes(),
            &AgentProgressRecord {
                schema_version: RUN_SCHEMA_VERSION,
                run_id: run_id.to_string(),
                epoch,
                model_iterations,
                compacted_messages,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                total_tokens: usage.total_tokens,
                updated_at_ts: now_u64(),
            },
        )
    }

    pub fn get_agent_progress(&self, run_id: &str) -> anyhow::Result<Option<AgentProgressRecord>> {
        self.get_state(NS_AGENT_PROGRESS, run_id.as_bytes())
    }

    /// Install a fenced host settlement during recovery. No execution guard is issued.
    pub async fn project_harness_outcome(
        &self,
        id: &str,
        status: RunStatus,
        at: u64,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(status != RunStatus::Running, "invalid harness outcome");
        let mut run = self.get_run(id)?.ok_or_else(|| anyhow::anyhow!("run record missing"))?;
        let step_status = status;
        for mut step in self.list_steps(id)? {
            if step.status == RunStatus::Running {
                step.status = step_status;
                step.completed_at_ts = Some(at);
                step.error = error.map(str::to_owned);
                self.put_step(&step)?;
            }
        }
        if run.status != status {
            run.status = status;
            run.completed_at_ts = Some(at);
            run.updated_at_ts = at;
            run.current_step_id = None;
            run.error = error.map(str::to_owned);
            if status == RunStatus::Completed {
                run.phase = RunPhase::Complete;
            }
            self.put_run(&run)?;
        }
        Ok(())
    }

    pub async fn recover_incomplete(&self) -> anyhow::Result<RecoveryReport> {
        let error = "run interrupted by process restart";
        let mut steps = 0;
        for mut step in self.scan_state_prefix::<StepRecord>(NS_RUN_STEPS, &[])? {
            if step.status != RunStatus::Running
                || crate::harness::ledger::AttemptLedger::preserve_run(self.state(), &step.run_id)?
            {
                continue;
            }
            step.status = RunStatus::Interrupted;
            step.completed_at_ts = Some(now_u64());
            step.error = Some(error.to_string());
            self.put_step(&step)?;
            steps += 1;
        }

        let mut runs = 0;
        for mut run in self.scan_state_prefix::<RunRecord>(NS_RUNS, &[])? {
            if run.status != RunStatus::Running
                || crate::harness::ledger::AttemptLedger::preserve_run(self.state(), &run.run_id)?
            {
                continue;
            }
            run.status = RunStatus::Interrupted;
            run.updated_at_ts = now_u64();
            run.completed_at_ts = Some(run.updated_at_ts);
            run.error = Some(error.to_string());
            self.put_run(&run)?;
            runs += 1;
        }

        Ok(RecoveryReport { runs, steps })
    }

    fn put_run(&self, record: &RunRecord) -> anyhow::Result<()> {
        self.put_state(NS_RUNS, record.run_id.as_bytes(), record)
    }

    fn put_step(&self, step: &StepRecord) -> anyhow::Result<()> {
        self.put_state(NS_RUN_STEPS, format!("{}:{:020}", step.run_id, step.step_id).as_bytes(), step)
    }
}

pub struct RunGuard {
    engine: RunEngine,
    context: RunContext,
    record: RunRecord,
    active_step: Option<StepRecord>,
    next_step_id: u64,
    finalized: bool,
}

impl RunGuard {
    pub fn context(&self) -> &RunContext {
        &self.context
    }

    pub fn begin_step(&mut self, phase: RunPhase) -> anyhow::Result<RunContext> {
        anyhow::ensure!(
            self.active_step.is_none(),
            "cannot begin a run step while another step is active"
        );
        let step_id = self.next_step_id;
        self.next_step_id = self.next_step_id.saturating_add(1);
        let now = now_u64();
        let step = StepRecord {
            schema_version: RUN_SCHEMA_VERSION,
            run_id: self.context.run_id.clone(),
            step_id,
            phase,
            status: RunStatus::Running,
            started_at_ts: now,
            completed_at_ts: None,
            error: None,
        };
        self.engine.put_step(&step)?;
        self.active_step = Some(step);
        self.record.phase = phase;
        self.record.current_step_id = Some(step_id);
        self.record.updated_at_ts = now;
        self.engine.put_run(&self.record)?;
        Ok(self.context.with_step(step_id))
    }

    pub fn complete_step(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.active_step.is_some(),
            "cannot complete a run step when no step is active"
        );
        self.finish_step(RunStatus::Completed, None)
    }

    pub fn fail_step(&mut self, cause: StopCause, error: &str) -> anyhow::Result<()> {
        self.finish_step(cause.status(), Some(error))
    }

    pub async fn complete(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.active_step.is_none(),
            "cannot complete a run while a step is active"
        );
        self.finalize(RunStatus::Completed, None).await
    }

    pub async fn fail(&mut self, cause: StopCause, error: &str) -> anyhow::Result<()> {
        self.finalize(cause.status(), Some(error)).await
    }

    fn finish_step(&mut self, status: RunStatus, error: Option<&str>) -> anyhow::Result<()> {
        let Some(mut step) = self.active_step.take() else {
            return Ok(());
        };
        let now = now_u64();
        step.status = status;
        step.completed_at_ts = Some(now);
        step.error = error.map(str::to_string);
        self.engine.put_step(&step)?;
        self.record.current_step_id = None;
        self.record.updated_at_ts = now;
        self.engine.put_run(&self.record)?;
        Ok(())
    }

    async fn finalize(&mut self, status: RunStatus, error: Option<&str>) -> anyhow::Result<()> {
        if self.finalized {
            return Ok(());
        }
        if self.active_step.is_some() {
            let step_status = if status == RunStatus::Cancelled {
                RunStatus::Cancelled
            } else {
                RunStatus::Failed
            };
            self.finish_step(step_status, Some(error.unwrap_or("run terminated")))?;
        }
        let now = now_u64();
        self.record.status = status;
        if status == RunStatus::Completed {
            self.record.phase = RunPhase::Complete;
        }
        self.record.current_step_id = None;
        self.record.updated_at_ts = now;
        self.record.completed_at_ts = Some(now);
        self.record.error = error.map(str::to_string);
        self.engine.put_run(&self.record)?;
        self.finalized = true;
        Ok(())
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.finalized
            || crate::harness::ledger::AttemptLedger::preserve_run(
                self.engine.state(),
                &self.context.run_id,
            )
            .unwrap_or(true)
        {
            return;
        }
        let error = "run future dropped before finalization";
        let _ = self.finish_step(RunStatus::Cancelled, Some(error));
        let now = now_u64();
        self.record.status = RunStatus::Cancelled;
        self.record.current_step_id = None;
        self.record.updated_at_ts = now;
        self.record.completed_at_ts = Some(now);
        self.record.error = Some(error.to_string());
        if let Err(persist_error) = self.engine.put_run(&self.record) {
            tracing::error!(run_id = %self.context.run_id, "failed to persist dropped run: {persist_error}");
        }
    }
}

fn initial_record(context: &RunContext) -> RunRecord {
    let now = now_u64();
    RunRecord {
        schema_version: RUN_SCHEMA_VERSION,
        run_id: context.run_id.clone(),
        session_id: context.session_id.clone(),
        topic_id: context.topic_id,
        parent_run_id: context.parent_run_id.clone(),
        kind: context.kind,
        work: context.work,
        profile_id: context.profile_id.clone(),
        profile_revision: context.profile_revision,
        feature_digest: context.feature_digest.clone(),
        status: RunStatus::Running,
        phase: RunPhase::Prepare,
        attempt: context.attempt,
        current_step_id: None,
        started_at_ts: now,
        updated_at_ts: now,
        completed_at_ts: None,
        error: None,
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureSnapshot;

    fn setup() -> (tempfile::TempDir, Arc<RuntimeStore>, Arc<RunEngine>) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(tmp.path().join("store")).unwrap());
        let engine = Arc::new(RunEngine::new(store.clone()));
        (tmp, store, engine)
    }

    #[tokio::test]
    async fn run_lifecycle_complete_fail_and_drop_cancellation() {
        let (_tmp, store, engine) = setup();
        let features = FeatureSnapshot::default();

        let c1 = RunContext::chat("thread-1", &features);
        let id1 = c1.run_id.clone();
        let mut g1 = engine.begin(c1).await.unwrap();
        let step_ctx = g1.begin_step(RunPhase::Prepare).unwrap();
        assert_eq!((step_ctx.run_id.as_str(), step_ctx.step_id), (id1.as_str(), 1));
        g1.complete_step().unwrap();
        g1.complete().await.unwrap();
        let run1 = engine.get_run(&id1).unwrap().unwrap();
        assert_eq!((run1.status, run1.phase, engine.list_steps(&id1).unwrap().len()), (RunStatus::Completed, RunPhase::Complete, 1));

        let c2 = RunContext::chat("thread-1", &features);
        let id2 = c2.run_id.clone();
        {
            let mut g2 = engine.begin(c2).await.unwrap();
            g2.begin_step(RunPhase::AgentLoop).unwrap();
        }
        assert_eq!(engine.get_run(&id2).unwrap().unwrap().status, RunStatus::Cancelled);
        assert_eq!(engine.list_steps(&id2).unwrap()[0].status, RunStatus::Cancelled);

        let c3 = RunContext::chat("thread-1", &features);
        let id3 = c3.run_id.clone();
        let mut g3 = engine.begin(c3).await.unwrap();
        g3.begin_step(RunPhase::AgentLoop).unwrap();
        g3.fail(StopCause::Failed, "provider failed").await.unwrap();
        let run3 = engine.get_run(&id3).unwrap().unwrap();
        assert_eq!((run3.status, run3.error.as_deref()), (RunStatus::Failed, Some("provider failed")));
        assert_eq!(engine.list_steps(&id3).unwrap()[0].status, RunStatus::Failed);
        assert_eq!(store.list_recent_turns(3).await.unwrap().len(), 3);
    }

    #[test]
    fn agent_progress_and_child_context_lineage() {
        let (_tmp, _store, engine) = setup();
        let usage = crate::agent::types::TokenUsage { input_tokens: 120, output_tokens: 30, total_tokens: 150, ..Default::default() };
        engine.record_agent_progress("run-progress", 2, 41, 18, &usage).unwrap();
        let p = engine.get_agent_progress("run-progress").unwrap().unwrap();
        assert_eq!((p.epoch, p.model_iterations, p.compacted_messages, p.total_tokens), (2, 41, 18, 150));

        let parent = RunContext::chat("thread-1", &FeatureSnapshot::default());
        let child = parent.child(RunKind::Subagent, &FeatureSnapshot { profile_id: "worker".into(), ..FeatureSnapshot::default() });
        assert_eq!(child.session_id, parent.session_id);
        assert_eq!(child.parent_run_id.as_deref(), Some(parent.run_id.as_str()));
        assert_ne!(child.run_id, parent.run_id);
        assert_eq!(child.profile_id, "worker");
    }

    /// A child run is begun once: begun again, by the same call made again or
    /// by another caller that lost the race to begin it, it is `None`, and the
    /// record stays as the call that began it keeps it.
    #[tokio::test]
    async fn a_child_run_is_begun_once() {
        let (_tmp, store, engine) = setup();
        let features = FeatureSnapshot::default();
        let parent = RunContext::chat("parent", &features);
        let child = store.child_session("parent", &parent.run_id, "call-1").unwrap();
        let context = parent.in_child_session(&child.session, &child.run, &features);

        let mut first = engine.begin_child(context.clone()).await.unwrap().expect("the first begins the run");
        first.complete().await.unwrap();
        assert!(engine.begin_child(context).await.unwrap().is_none(), "the run has begun");
        assert_eq!(engine.get_run(&child.run).unwrap().unwrap().status, RunStatus::Completed, "left as its call ended it");
    }

    #[tokio::test]
    async fn startup_recovery_interrupts_unfinished_runs_and_steps() {
        let (_tmp, store, engine) = setup();
        let features = FeatureSnapshot::default();
        let id1 = {
            let c = RunContext::chat("thread-1", &features);
            let id = c.run_id.clone();
            std::mem::forget(engine.begin(c).await.unwrap());
            id
        };
        let id2 = {
            let c = RunContext::chat("thread-1", &features);
            let id = c.run_id.clone();
            let mut g = engine.begin(c).await.unwrap();
            g.begin_step(RunPhase::AgentLoop).unwrap();
            std::mem::forget(g);
            id
        };
        let report = engine.recover_incomplete().await.unwrap();
        assert_eq!((report.runs, report.steps), (2, 1));
        assert_eq!(engine.get_run(&id1).unwrap().unwrap().status, RunStatus::Interrupted);
        assert_eq!(engine.get_run(&id2).unwrap().unwrap().status, RunStatus::Interrupted);
        assert_eq!(engine.list_steps(&id2).unwrap()[0].status, RunStatus::Interrupted);
        assert!(store.list_recent_turns(2).await.unwrap().iter().all(|t| t.status == "interrupted"));
    }
}
