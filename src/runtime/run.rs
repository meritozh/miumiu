use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::house::broker::House;
use crate::runtime::store::RuntimeStore;
use crate::tools::types::AgentKind;

const NS_RUNS: &str = "runtime.runs";
const NS_RUN_STEPS: &str = "runtime.run_steps";
const RUN_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Chat,
    Subagent,
    Workflow,
    Memory,
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatus {
    fn legacy_status(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Prepare,
    AgentLoop,
    Commit,
    PostProcess,
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunContext {
    pub run_id: String,
    pub thread_id: String,
    pub parent_run_id: Option<String>,
    pub step_id: u64,
    pub agent_kind: AgentKind,
    pub attempt: u32,
    pub kind: RunKind,
}

impl RunContext {
    pub fn root(thread_id: impl Into<String>, kind: RunKind, agent_kind: AgentKind) -> Self {
        Self {
            run_id: uuid::Uuid::new_v4().to_string(),
            thread_id: thread_id.into(),
            parent_run_id: None,
            step_id: 0,
            agent_kind,
            attempt: 1,
            kind,
        }
    }

    pub fn chat(thread_id: impl Into<String>, agent_kind: AgentKind) -> Self {
        Self::root(thread_id, RunKind::Chat, agent_kind)
    }

    pub fn external(
        thread_id: impl Into<String>,
        run_id: impl Into<String>,
        agent_kind: AgentKind,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            thread_id: thread_id.into(),
            parent_run_id: None,
            step_id: 0,
            agent_kind,
            attempt: 1,
            kind: RunKind::Task,
        }
    }

    pub fn child(&self, kind: RunKind, agent_kind: AgentKind) -> Self {
        Self {
            run_id: uuid::Uuid::new_v4().to_string(),
            thread_id: self.thread_id.clone(),
            parent_run_id: Some(self.run_id.clone()),
            step_id: 0,
            agent_kind,
            attempt: 1,
            kind,
        }
    }

    pub fn with_step(&self, step_id: u64) -> Self {
        let mut context = self.clone();
        context.step_id = step_id;
        context
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub thread_id: String,
    pub parent_run_id: Option<String>,
    pub kind: RunKind,
    pub agent_kind: AgentKind,
    pub status: RunStatus,
    pub phase: RunPhase,
    pub attempt: u32,
    pub current_step_id: Option<u64>,
    pub started_at_ts: u64,
    pub updated_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub step_id: u64,
    pub phase: RunPhase,
    pub status: StepStatus,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub runs: usize,
    pub steps: usize,
    pub chat_turns: usize,
    pub conversation_turns: usize,
}

#[derive(Clone)]
pub struct RunEngine {
    store: Arc<RuntimeStore>,
    house: Arc<House>,
}

impl RunEngine {
    pub fn new(store: Arc<RuntimeStore>, house: Arc<House>) -> Self {
        Self { store, house }
    }

    pub async fn begin(&self, context: RunContext) -> anyhow::Result<RunGuard> {
        let now = now_u64();
        let mut record = RunRecord {
            schema_version: RUN_SCHEMA_VERSION,
            run_id: context.run_id.clone(),
            thread_id: context.thread_id.clone(),
            parent_run_id: context.parent_run_id.clone(),
            kind: context.kind,
            agent_kind: context.agent_kind,
            status: RunStatus::Running,
            phase: RunPhase::Prepare,
            attempt: context.attempt,
            current_step_id: None,
            started_at_ts: now,
            updated_at_ts: now,
            completed_at_ts: None,
            error: None,
        };
        self.put_run(&record)?;

        if context.kind == RunKind::Chat {
            if let Err(error) = self
                .store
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
        self.store.get_state(NS_RUNS, run_id.as_bytes())
    }

    pub fn list_runs(&self, limit: usize) -> anyhow::Result<Vec<RunRecord>> {
        let mut runs = self.store.scan_state(NS_RUNS)?;
        runs.sort_by_key(|run: &RunRecord| std::cmp::Reverse(run.started_at_ts));
        runs.truncate(limit);
        Ok(runs)
    }

    pub fn list_steps(&self, run_id: &str) -> anyhow::Result<Vec<StepRecord>> {
        let prefix = format!("{run_id}:");
        let mut steps = self
            .store
            .scan_state_prefix::<StepRecord>(NS_RUN_STEPS, prefix.as_bytes())?;
        steps.sort_by_key(|step| step.step_id);
        Ok(steps)
    }

    pub async fn recover_incomplete(&self) -> anyhow::Result<RecoveryReport> {
        let error = "run interrupted by process restart";
        let mut recovered_steps = 0;
        for mut step in self.store.scan_state::<StepRecord>(NS_RUN_STEPS)? {
            if step.status != StepStatus::Running {
                continue;
            }
            step.status = StepStatus::Interrupted;
            step.completed_at_ts = Some(now_u64());
            step.error = Some(error.to_string());
            self.put_step(&step)?;
            recovered_steps += 1;
        }

        let mut recovered_runs = 0;
        for mut run in self.store.scan_state::<RunRecord>(NS_RUNS)? {
            if run.status != RunStatus::Running {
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
            .store
            .interrupt_running_chat_turns("turn interrupted by process restart")
            .await?;
        let recovered_conversation_turns = self
            .store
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
        self.store
            .put_state(NS_RUNS, record.run_id.as_bytes(), record)
    }

    fn put_step(&self, step: &StepRecord) -> anyhow::Result<()> {
        let key = format!("{}:{:020}", step.run_id, step.step_id);
        self.store.put_state(NS_RUN_STEPS, key.as_bytes(), step)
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
                .store
                .finish_chat_turn(&self.context.run_id, status.legacy_status(), error)
                .await
        } else {
            Ok(())
        };
        self.engine
            .house
            .end_turn(self.context.agent_kind.as_str(), &self.context.run_id)
            .await;
        legacy_result
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.finalized {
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

        let store = self.engine.store.clone();
        let house = self.engine.house.clone();
        let context = self.context.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if context.kind == RunKind::Chat {
                    let _ = store
                        .finish_chat_turn(&context.run_id, "cancelled", Some(error))
                        .await;
                }
                house
                    .end_turn(context.agent_kind.as_str(), &context.run_id)
                    .await;
            });
        }
    }
}

fn is_cancellation_error(error: &str) -> bool {
    error.contains("aborted") || error.contains("cancelled")
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::house::types::{HousePolicy, TicketRequest, TicketResult};

    fn setup() -> (tempfile::TempDir, Arc<RuntimeStore>, Arc<RunEngine>) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(tmp.path().join("store")).unwrap());
        let house = Arc::new(House::new(vec![]));
        let engine = Arc::new(RunEngine::new(store.clone(), house));
        (tmp, store, engine)
    }

    #[tokio::test]
    async fn run_and_steps_persist_through_completion() {
        let (_tmp, store, engine) = setup();
        let context = RunContext::chat("thread-1", AgentKind::Main);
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
        let context = RunContext::chat("thread-1", AgentKind::Main);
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

    #[tokio::test]
    async fn startup_recovery_interrupts_unfinished_runs() {
        let (_tmp, store, engine) = setup();
        let context = RunContext::chat("thread-1", AgentKind::Main);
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
        let context = RunContext::chat("thread-1", AgentKind::Main);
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
        let context = RunContext::chat("thread-1", AgentKind::Main);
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

    #[tokio::test]
    async fn finalization_releases_house_counter_for_canonical_run_id() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(tmp.path().join("store")).unwrap());
        let house = Arc::new(House::new(vec![HousePolicy {
            agent_type: "main".to_string(),
            allowed_domains: vec!["read".to_string()],
            max_tickets_per_turn: Some(1),
        }]));
        let engine = RunEngine::new(store, house.clone());
        let context = RunContext::chat("thread-1", AgentKind::Main);
        let request = TicketRequest {
            agent_type: "main".to_string(),
            domain: "read".to_string(),
            scope: None,
            turn_id: Some(context.run_id.clone()),
        };
        let mut guard = engine.begin(context).await.unwrap();

        assert!(matches!(
            house.request_ticket(&request).await,
            TicketResult::Granted { .. }
        ));
        assert!(matches!(
            house.request_ticket(&request).await,
            TicketResult::Denied { .. }
        ));

        guard.complete().await.unwrap();
        assert!(matches!(
            house.request_ticket(&request).await,
            TicketResult::Granted { .. }
        ));
    }

    #[test]
    fn child_context_preserves_thread_and_parent_lineage() {
        let parent = RunContext::chat("thread-1", AgentKind::Main);
        let child = parent.child(RunKind::Subagent, AgentKind::Subagent);
        assert_eq!(child.thread_id, parent.thread_id);
        assert_eq!(child.parent_run_id.as_deref(), Some(parent.run_id.as_str()));
        assert_ne!(child.run_id, parent.run_id);
    }
}
