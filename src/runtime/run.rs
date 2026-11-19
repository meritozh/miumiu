//! Host projection of the durable run lifecycle onto legacy chat records.
use crate::runtime::store::RuntimeStore;
pub use plugin_runs::{
    AgentProgressRecord, RecoveryReport, RunContext, RunEngine, RunGuard, RunKind, RunPhase,
    RunRecord, RunStatus, StepRecord, StepStatus,
};
pub(crate) use plugin_runs::{ReservedRunCommit, ReservedStart};
use std::sync::Arc;
impl plugin_runs::RunStorage for RuntimeStore {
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
    ) -> anyhow::Result<(Vec<plugin_runs::ToolReceiptFact>, Option<Vec<u8>>)> {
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
