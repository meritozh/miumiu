//! Durable run lifecycle.
//!
//! The implementation was moved to the `plugin-runs` crate (Phase 2b). This
//! module is now a re-export shim so existing `crate::runtime::run::*` paths
//! keep working unchanged. The integration tests that need the concrete
//! `RuntimeStore` remain here.

pub use plugin_runs::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureSnapshot;
    use crate::runtime::store::RuntimeStore;
    use std::sync::Arc;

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
}
