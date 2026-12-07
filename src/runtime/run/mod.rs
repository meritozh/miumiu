//! Host projection and durable run, step and work reservation lifecycle over one MMDB StateStore.
use crate::runtime::store::RuntimeStore;

use std::sync::Arc;

use serde::{Deserialize, Serialize};
mod reserved;
pub use reserved::{ReservedRunCommit, ReservedStart};

pub use miumiu_contracts::run::*;
pub use miumiu_core::{RunContext, RunKind, RunPhase};
use mmdb::StateStore;
use serde::de::DeserializeOwned;

const NS_RUNS: &str = "runtime.runs";
const NS_RUN_STEPS: &str = "runtime.run_steps";
const NS_AGENT_PROGRESS: &str = "runtime.agent_progress";
const RUN_SCHEMA_VERSION: u32 = 2;

pub trait RunStorage: RunProjections {
    fn shared_state(&self) -> Arc<StateStore>;
}

#[derive(Clone)]
pub struct RunEngine {
    state: Arc<StateStore>,
    projections: Arc<dyn RunProjections>,
}

impl RunEngine {
    fn put_state<T: Serialize>(&self, ns: &str, key: &[u8], record: &T) -> anyhow::Result<()> {
        self.state.put(ns, key, serde_json::to_value(record)?)?;
        Ok(())
    }
    fn get_state<T: DeserializeOwned>(&self, ns: &str, key: &[u8]) -> anyhow::Result<Option<T>> {
        self.state
            .get(ns, key)?
            .map(|e| serde_json::from_value(e.value))
            .transpose()
            .map_err(Into::into)
    }
    fn scan_state<T: DeserializeOwned>(&self, ns: &str) -> anyhow::Result<Vec<T>> {
        self.scan_state_prefix(ns, &[])
    }
    fn scan_state_prefix<T: DeserializeOwned>(
        &self,
        ns: &str,
        prefix: &[u8],
    ) -> anyhow::Result<Vec<T>> {
        self.state
            .scan_prefix(ns, prefix, usize::MAX)?
            .into_iter()
            .map(|row| Ok(serde_json::from_value(row.value)?))
            .collect()
    }

    pub fn tool_receipts(
        &self,
        run: &str,
        after: Option<&[u8]>,
    ) -> anyhow::Result<(Vec<ToolReceiptFact>, Option<Vec<u8>>)> {
        self.projections.tool_receipts(run, after)
    }

    pub fn new(projections: Arc<impl RunStorage + 'static>) -> Self {
        Self {
            state: projections.shared_state(),
            projections,
        }
    }

    pub async fn begin(&self, context: RunContext) -> anyhow::Result<RunGuard> {
        anyhow::ensure!(
            context.work.is_none() && context.kind != RunKind::Work,
            "work runs require a durable reservation and execution authority"
        );
        self.projections.claim_chat_session(&context.thread_id)?;
        self.begin_owned(context).await
    }

    pub async fn begin_delegated(&self, context: RunContext) -> anyhow::Result<RunGuard> {
        anyhow::ensure!(
            context.kind == RunKind::Subagent
                && context.work.is_none()
                && context.parent_run_id.is_some(),
            "invalid child Run"
        );
        self.projections.claim_delegated_session(&context)?;
        self.begin_owned(context).await
    }

    async fn begin_owned(&self, context: RunContext) -> anyhow::Result<RunGuard> {
        anyhow::ensure!(
            self.get_run(&context.run_id)?
                .is_none_or(|r| r.work.is_none()),
            "ordinary run cannot replace a work run"
        );
        let mut record = initial_record(&context);
        self.put_run(&record)?;

        if context.kind == RunKind::Chat {
            if let Err(error) = self
                .projections
                .start_chat_turn(&context.thread_id, &context.run_id)
                .await
            {
                record.status = RunStatus::Failed;
                record.completed_at_ts = Some(now_u64());
                record.updated_at_ts = now_u64();
                record.error = Some(error.to_string());
                let _ = self.put_run(&record);
                return Err(error);
            }
        }

        Ok(RunGuard {
            engine: self.clone(),
            context,
            record,
            active_step: None,
            next_step_id: 1,
            finalized: false,
        })
    }

    pub fn get_run(&self, run_id: &str) -> anyhow::Result<Option<RunRecord>> {
        self.get_state(NS_RUNS, run_id.as_bytes())
    }

    pub fn list_runs(&self, limit: usize) -> anyhow::Result<Vec<RunRecord>> {
        let mut runs = self.scan_state(NS_RUNS)?;
        runs.sort_by_key(|run: &RunRecord| std::cmp::Reverse(run.started_at_ts));
        runs.truncate(limit);
        Ok(runs)
    }

    pub fn list_steps(&self, run_id: &str) -> anyhow::Result<Vec<StepRecord>> {
        let prefix = format!("{run_id}:");
        let mut steps = self.scan_state_prefix::<StepRecord>(NS_RUN_STEPS, prefix.as_bytes())?;
        steps.sort_by_key(|step| step.step_id);
        Ok(steps)
    }

    /// Keyset pagination for execution inspectors. No complete run history is
    /// loaded, and the cursor cannot select steps from another run.
    pub fn steps_page(
        &self,
        run_id: &str,
        after: u64,
        limit: usize,
    ) -> anyhow::Result<(Vec<StepRecord>, Option<u64>)> {
        anyhow::ensure!((1..=200).contains(&limit), "invalid step page size");
        let prefix = format!("{run_id}:");
        let cursor = format!("{prefix}{after:020}");
        let page = self.state.scan_page_after(
            NS_RUN_STEPS,
            &prefix,
            Some(cursor.as_bytes()),
            limit,
            200,
        )?;
        let rows = page
            .entries
            .into_iter()
            .map(|row| serde_json::from_value::<StepRecord>(row.value))
            .collect::<Result<Vec<_>, _>>()?;
        let next = page
            .next_after
            .map(|key| -> anyhow::Result<u64> {
                let key = std::str::from_utf8(&key)?;
                Ok(key
                    .strip_prefix(&prefix)
                    .ok_or_else(|| anyhow::anyhow!("invalid step cursor"))?
                    .parse()?)
            })
            .transpose()?;
        Ok((rows, next))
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

    /// Install a fenced host settlement during recovery. No execution guard is
    /// issued. A previously projected result is a no-op.
    pub async fn project_harness_outcome(
        &self,
        id: &str,
        status: RunStatus,
        at: u64,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(
                status,
                RunStatus::Completed | RunStatus::Cancelled | RunStatus::Failed
            ),
            "invalid harness outcome"
        );
        let mut run = self
            .get_run(id)?
            .ok_or_else(|| anyhow::anyhow!("run record missing"))?;
        for mut step in self.list_steps(id)? {
            if step.status == StepStatus::Running {
                step.status = match status {
                    RunStatus::Completed => StepStatus::Completed,
                    RunStatus::Cancelled => StepStatus::Cancelled,
                    _ => StepStatus::Failed,
                };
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
        if run.kind == RunKind::Chat {
            self.projections
                .finish_chat_turn(id, status.legacy_status(), error)
                .await?;
        }
        Ok(())
    }

    pub async fn recover_incomplete(&self) -> anyhow::Result<RecoveryReport> {
        let error = "run interrupted by process restart";
        let mut recovered_steps = 0;
        for mut step in self.scan_state::<StepRecord>(NS_RUN_STEPS)? {
            if step.status != StepStatus::Running
                || self.projections.preserve_unresolved_run(&step.run_id)?
            {
                continue;
            }
            step.status = StepStatus::Interrupted;
            step.completed_at_ts = Some(now_u64());
            step.error = Some(error.to_string());
            self.put_step(&step)?;
            recovered_steps += 1;
        }

        let mut recovered_runs = 0;
        for mut run in self.scan_state::<RunRecord>(NS_RUNS)? {
            if run.status != RunStatus::Running
                || self.projections.preserve_unresolved_run(&run.run_id)?
            {
                continue;
            }
            run.status = RunStatus::Interrupted;
            run.updated_at_ts = now_u64();
            run.completed_at_ts = Some(run.updated_at_ts);
            run.error = Some(error.to_string());
            self.put_run(&run)?;
            recovered_runs += 1;
        }

        let recovered_turns = self
            .projections
            .interrupt_running_chat_turns("turn interrupted by process restart")
            .await?;
        let recovered_conversation_turns = self
            .projections
            .interrupt_running_conversation_turns("turn interrupted by process restart")
            .await?;

        Ok(RecoveryReport {
            runs: recovered_runs,
            steps: recovered_steps,
            chat_turns: recovered_turns,
            conversation_turns: recovered_conversation_turns,
        })
    }

    fn put_run(&self, record: &RunRecord) -> anyhow::Result<()> {
        self.put_state(NS_RUNS, record.run_id.as_bytes(), record)
    }

    fn put_step(&self, step: &StepRecord) -> anyhow::Result<()> {
        let key = format!("{}:{:020}", step.run_id, step.step_id);
        self.put_state(NS_RUN_STEPS, key.as_bytes(), step)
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
        if self.active_step.is_some() {
            anyhow::bail!("cannot begin a run step while another step is active");
        }

        let step_id = self.next_step_id;
        self.next_step_id = self.next_step_id.saturating_add(1);
        let now = now_u64();
        let step = StepRecord {
            schema_version: RUN_SCHEMA_VERSION,
            run_id: self.context.run_id.clone(),
            step_id,
            phase,
            status: StepStatus::Running,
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
        let Some(active) = self.active_step.as_ref() else {
            anyhow::bail!("cannot complete a run step when no step is active");
        };
        let mut completed = active.clone();
        completed.status = StepStatus::Completed;
        completed.completed_at_ts = Some(now_u64());
        self.engine.put_step(&completed)?;
        self.active_step = None;
        self.record.current_step_id = None;
        self.record.updated_at_ts = completed
            .completed_at_ts
            .unwrap_or(self.record.updated_at_ts);
        self.engine.put_run(&self.record)?;
        Ok(())
    }

    pub fn fail_step(&mut self, error: &str) -> anyhow::Result<()> {
        let status = if is_cancellation_error(error) {
            StepStatus::Cancelled
        } else {
            StepStatus::Failed
        };
        self.finish_active_step(status, error)
    }

    pub async fn complete(&mut self) -> anyhow::Result<()> {
        if self.active_step.is_some() {
            anyhow::bail!("cannot complete a run while a step is active");
        }
        self.finalize(RunStatus::Completed, None).await
    }

    pub async fn fail(&mut self, error: &str) -> anyhow::Result<()> {
        let status = if is_cancellation_error(error) {
            RunStatus::Cancelled
        } else {
            RunStatus::Failed
        };
        self.finalize(status, Some(error)).await
    }

    fn finish_active_step(&mut self, status: StepStatus, error: &str) -> anyhow::Result<()> {
        let Some(active) = self.active_step.as_ref() else {
            return Ok(());
        };
        let mut failed = active.clone();
        failed.status = status;
        failed.completed_at_ts = Some(now_u64());
        failed.error = Some(error.to_string());
        self.engine.put_step(&failed)?;
        self.active_step = None;
        self.record.current_step_id = None;
        self.record.updated_at_ts = failed.completed_at_ts.unwrap_or(self.record.updated_at_ts);
        self.engine.put_run(&self.record)?;
        Ok(())
    }

    async fn finalize(&mut self, status: RunStatus, error: Option<&str>) -> anyhow::Result<()> {
        if self.finalized {
            return Ok(());
        }

        if self.active_step.is_some() {
            let step_status = if status == RunStatus::Cancelled {
                StepStatus::Cancelled
            } else {
                StepStatus::Failed
            };
            self.finish_active_step(step_status, error.unwrap_or("run terminated"))?;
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

        let legacy_result = if self.context.kind == RunKind::Chat {
            self.engine
                .projections
                .finish_chat_turn(&self.context.run_id, status.legacy_status(), error)
                .await
        } else {
            Ok(())
        };
        legacy_result
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }

        if self
            .engine
            .projections
            .preserve_unresolved_run(&self.context.run_id)
            .unwrap_or(true)
        {
            return;
        }
        let error = "run future dropped before finalization";
        let _ = self.finish_active_step(StepStatus::Cancelled, error);
        let now = now_u64();
        self.record.status = RunStatus::Cancelled;
        self.record.current_step_id = None;
        self.record.updated_at_ts = now;
        self.record.completed_at_ts = Some(now);
        self.record.error = Some(error.to_string());
        if let Err(persist_error) = self.engine.put_run(&self.record) {
            tracing::error!(
                run_id = %self.context.run_id,
                "failed to persist dropped run: {persist_error}"
            );
        }

        let store = self.engine.projections.clone();
        let context = self.context.clone();
        if context.kind == RunKind::Chat {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = store
                        .finish_chat_turn(&context.run_id, "cancelled", Some(error))
                        .await;
                });
            }
        }
    }
}

fn initial_record(context: &RunContext) -> RunRecord {
    let now = now_u64();
    RunRecord {
        schema_version: RUN_SCHEMA_VERSION,
        run_id: context.run_id.clone(),
        thread_id: context.thread_id.clone(),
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

fn is_cancellation_error(error: &str) -> bool {
    error.contains("aborted") || error.contains("cancelled")
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

impl RunStorage for RuntimeStore {
    fn shared_state(&self) -> Arc<mmdb::StateStore> {
        RuntimeStore::shared_state(self)
    }
}
#[async_trait::async_trait]
impl miumiu_contracts::run::RunProjections for RuntimeStore {
    fn preserve_unresolved_run(&self, id: &str) -> anyhow::Result<bool> {
        crate::harness::ledger::AttemptLedger::preserve_run(self.state(), id)
    }
    fn claim_chat_session(&self, id: &str) -> anyhow::Result<()> {
        RuntimeStore::claim_chat_session(self, id)
    }
    fn claim_delegated_session(&self, run: &RunContext) -> anyhow::Result<()> {
        let parent = run
            .parent_run_id
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("child lacks parent"))?;
        let ledger = crate::harness::ledger::AttemptLedger::new(self.shared_state());
        anyhow::ensure!(
            ledger.owns_child(parent, &run.run_id)?,
            "child lacks a parent reservation"
        );
        self.claim_internal_session(
            &run.thread_id,
            crate::runtime::store::InternalSessionPurpose::HarnessChild {
                parent_run_id: parent.clone(),
                run_id: run.run_id.clone(),
            },
        )
    }
    fn work_session_owner(&self, id: &str) -> anyhow::Result<Option<miumiu_core::WorkId>> {
        RuntimeStore::work_session_owner(self, id)
    }
    fn tool_receipts(
        &self,
        run: &str,
        after: Option<&[u8]>,
    ) -> anyhow::Result<(Vec<ToolReceiptFact>, Option<Vec<u8>>)> {
        RuntimeStore::tool_receipts(self, run, after)
    }
    async fn start_chat_turn(&self, session: &str, run: &str) -> anyhow::Result<()> {
        RuntimeStore::start_chat_turn(self, session, run).await
    }
    async fn finish_chat_turn(
        &self,
        run: &str,
        status: &str,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        RuntimeStore::finish_chat_turn(self, run, status, error).await
    }
    async fn interrupt_running_chat_turns(&self, error: &str) -> anyhow::Result<usize> {
        RuntimeStore::interrupt_running_chat_turns(self, error).await
    }
    async fn interrupt_running_conversation_turns(&self, error: &str) -> anyhow::Result<usize> {
        RuntimeStore::interrupt_running_conversation_turns(self, error).await
    }
}
#[cfg(test)]
use crate::features::FeatureSnapshot;
#[cfg(test)]
mod tests {
    use super::*;

    fn features() -> FeatureSnapshot {
        FeatureSnapshot::default()
    }

    fn setup() -> (tempfile::TempDir, Arc<RuntimeStore>, Arc<RunEngine>) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(tmp.path().join("store")).unwrap());
        let engine = Arc::new(RunEngine::new(store.clone()));
        (tmp, store, engine)
    }

    #[tokio::test]
    async fn run_and_steps_persist_through_completion() {
        let (_tmp, store, engine) = setup();
        let context = RunContext::chat("thread-1", &features());
        let run_id = context.run_id.clone();
        let mut guard = engine.begin(context).await.unwrap();

        let step_context = guard.begin_step(RunPhase::Prepare).unwrap();
        assert_eq!(step_context.run_id, run_id);
        assert_eq!(step_context.step_id, 1);
        guard.complete_step().unwrap();
        guard.complete().await.unwrap();

        let run = engine.get_run(&run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(run.phase, RunPhase::Complete);
        assert_eq!(engine.list_steps(&run_id).unwrap().len(), 1);
        assert_eq!(
            store.list_recent_turns(1).await.unwrap()[0].status,
            "completed"
        );
    }

    #[tokio::test]
    async fn dropped_guard_cancels_run_and_chat_turn() {
        let (_tmp, store, engine) = setup();
        let context = RunContext::chat("thread-1", &features());
        let run_id = context.run_id.clone();
        {
            let mut guard = engine.begin(context).await.unwrap();
            guard.begin_step(RunPhase::AgentLoop).unwrap();
        }
        tokio::task::yield_now().await;

        assert_eq!(
            engine.get_run(&run_id).unwrap().unwrap().status,
            RunStatus::Cancelled
        );
        assert_eq!(
            store.list_recent_turns(1).await.unwrap()[0].status,
            "cancelled"
        );
        assert_eq!(
            engine.list_steps(&run_id).unwrap()[0].status,
            StepStatus::Cancelled
        );
    }

    #[test]
    fn agent_progress_is_persisted_independently_from_run_updates() {
        let (_tmp, _store, engine) = setup();
        let usage = crate::agent::types::TokenUsage {
            input_tokens: 120,
            output_tokens: 30,
            total_tokens: 150,
            ..Default::default()
        };

        engine
            .record_agent_progress("run-progress", 2, 41, 18, &usage)
            .unwrap();
        let progress = engine.get_agent_progress("run-progress").unwrap().unwrap();

        assert_eq!(progress.epoch, 2);
        assert_eq!(progress.model_iterations, 41);
        assert_eq!(progress.compacted_messages, 18);
        assert_eq!(progress.total_tokens, 150);
    }

    #[tokio::test]
    async fn startup_recovery_interrupts_unfinished_runs() {
        let (_tmp, store, engine) = setup();
        let context = RunContext::chat("thread-1", &features());
        let run_id = context.run_id.clone();
        let guard = engine.begin(context).await.unwrap();
        std::mem::forget(guard);

        let report = engine.recover_incomplete().await.unwrap();
        assert_eq!(report.runs, 1);
        assert_eq!(report.steps, 0);
        assert_eq!(report.chat_turns, 1);
        assert_eq!(
            engine.get_run(&run_id).unwrap().unwrap().status,
            RunStatus::Interrupted
        );
        assert_eq!(
            store.list_recent_turns(1).await.unwrap()[0].status,
            "interrupted"
        );
    }

    #[tokio::test]
    async fn startup_recovery_interrupts_active_steps() {
        let (_tmp, _store, engine) = setup();
        let context = RunContext::chat("thread-1", &features());
        let run_id = context.run_id.clone();
        let mut guard = engine.begin(context).await.unwrap();
        guard.begin_step(RunPhase::AgentLoop).unwrap();
        std::mem::forget(guard);

        let report = engine.recover_incomplete().await.unwrap();

        assert_eq!(report.runs, 1);
        assert_eq!(report.steps, 1);
        let steps = engine.list_steps(&run_id).unwrap();
        assert_eq!(steps[0].status, StepStatus::Interrupted);
        assert_eq!(
            steps[0].error.as_deref(),
            Some("run interrupted by process restart")
        );
    }

    #[tokio::test]
    async fn failed_run_closes_active_step_and_legacy_turn() {
        let (_tmp, store, engine) = setup();
        let context = RunContext::chat("thread-1", &features());
        let run_id = context.run_id.clone();
        let mut guard = engine.begin(context).await.unwrap();
        guard.begin_step(RunPhase::AgentLoop).unwrap();
        guard.fail("provider failed").await.unwrap();

        let run = engine.get_run(&run_id).unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(run.error.as_deref(), Some("provider failed"));
        let steps = engine.list_steps(&run_id).unwrap();
        assert_eq!(steps[0].status, StepStatus::Failed);
        assert_eq!(
            store.list_recent_turns(1).await.unwrap()[0].status,
            "failed"
        );
    }

    #[test]
    fn child_context_preserves_thread_and_parent_lineage() {
        let parent_features = features();
        let child_features = FeatureSnapshot {
            profile_id: "worker".to_string(),
            ..FeatureSnapshot::default()
        };
        let parent = RunContext::chat("thread-1", &parent_features);
        let child = parent.child(RunKind::Subagent, &child_features);
        assert_eq!(child.thread_id, parent.thread_id);
        assert_eq!(child.parent_run_id.as_deref(), Some(parent.run_id.as_str()));
        assert_ne!(child.run_id, parent.run_id);
        assert_eq!(child.profile_id, "worker");
    }
}
