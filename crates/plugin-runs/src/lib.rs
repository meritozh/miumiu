//! Durable run lifecycle host plugin.
//!
//! Owns `RunEngine` / `RunGuard`: begins runs and steps, persists run/step
//! records and agent progress, and settles interrupted executions at startup.
//!
//! Dependency boundary: depends on miumiu-contracts + miumiu-core +
//! miumiu-storage-contracts. It reaches the durable store through the
//! object-safe `RunStoreLease` trait and never names the concrete
//! `RuntimeStore` (which lives in `plugin-store`).

use std::sync::Arc;

use nucleus_core::ServiceKey;

pub use miumiu_core::{RunContext, RunKind, RunPhase};
pub use miumiu_storage_contracts::{
    AgentProgressRecord, RecoveryReport, RunRecord, RunStatus, RunStoreLease,
    ShadowIterationRecord, StepRecord, StepStatus,
};

const RUN_SCHEMA_VERSION: u32 = 2;

/// ServiceKey for the [`RunEngine`] singleton.
pub const RUNS: ServiceKey<RunEngine> = ServiceKey::new("miumiu/runs");

#[derive(Clone)]
pub struct RunEngine {
    store: Arc<dyn RunStoreLease>,
}

impl RunEngine {
    pub fn new(store: Arc<dyn RunStoreLease>) -> Self {
        Self { store }
    }

    pub async fn begin(&self, context: RunContext) -> anyhow::Result<RunGuard> {
        let now = now_u64();
        let mut record = RunRecord {
            schema_version: RUN_SCHEMA_VERSION,
            run_id: context.run_id.clone(),
            thread_id: context.thread_id.clone(),
            parent_run_id: context.parent_run_id.clone(),
            kind: context.kind,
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
        self.store.get_run(run_id)
    }

    pub fn list_runs(&self, limit: usize) -> anyhow::Result<Vec<RunRecord>> {
        let mut runs = self.store.scan_runs()?;
        runs.sort_by_key(|run: &RunRecord| std::cmp::Reverse(run.started_at_ts));
        runs.truncate(limit);
        Ok(runs)
    }

    pub fn list_steps(&self, run_id: &str) -> anyhow::Result<Vec<StepRecord>> {
        let prefix = format!("{run_id}:");
        let mut steps = self.store.scan_steps_prefixed(&prefix)?;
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
        self.store.put_agent_progress(&AgentProgressRecord {
            schema_version: RUN_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            epoch,
            model_iterations,
            compacted_messages,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            updated_at_ts: now_u64(),
        })
    }

    pub fn get_agent_progress(&self, run_id: &str) -> anyhow::Result<Option<AgentProgressRecord>> {
        self.store.get_agent_progress(run_id)
    }

    /// Persist one shadow-planner iteration metadata record.
    pub fn record_shadow_iteration(&self, record: &ShadowIterationRecord) -> anyhow::Result<()> {
        self.store.put_shadow_iteration(record)
    }

    /// List shadow-planner iteration records for a run, in insertion order.
    pub fn list_shadow_iterations(
        &self,
        run_id: &str,
    ) -> anyhow::Result<Vec<ShadowIterationRecord>> {
        self.store.scan_shadow_iterations(run_id)
    }

    pub async fn recover_incomplete(&self) -> anyhow::Result<RecoveryReport> {
        let error = "run interrupted by process restart";
        let mut recovered_steps = 0;
        for mut step in self.store.scan_steps()? {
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
        for mut run in self.store.scan_runs()? {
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
        self.store.put_run(record)
    }

    fn put_step(&self, step: &StepRecord) -> anyhow::Result<()> {
        self.store.put_step(step)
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
        let context = self.context.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if context.kind == RunKind::Chat {
                    let _ = store
                        .finish_chat_turn(&context.run_id, "cancelled", Some(error))
                        .await;
                }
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

pub mod shadow_sink;
pub use shadow_sink::{BundleShadowSink, BundleShadowSinkPlugin};

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_core::FeatureSnapshot;

    fn features() -> FeatureSnapshot {
        FeatureSnapshot::default()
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

    use miumiu_contracts::llm::{CacheStatus, UsageSource};
    use miumiu_contracts::prompts::SegmentDigestView;
    use std::sync::Mutex;

    /// Minimal in-memory lease that only stores shadow iterations; the other
    /// RunStoreLease methods are unused by the round-trip test.
    struct ShadowOnlyLease {
        records: Mutex<Vec<ShadowIterationRecord>>,
    }

    #[async_trait::async_trait]
    impl RunStoreLease for ShadowOnlyLease {
        fn put_run(&self, _record: &RunRecord) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn get_run(&self, _run_id: &str) -> anyhow::Result<Option<RunRecord>> {
            anyhow::bail!("unused")
        }
        fn scan_runs(&self) -> anyhow::Result<Vec<RunRecord>> {
            anyhow::bail!("unused")
        }
        fn put_step(&self, _step: &StepRecord) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn scan_steps(&self) -> anyhow::Result<Vec<StepRecord>> {
            anyhow::bail!("unused")
        }
        fn scan_steps_prefixed(&self, _prefix: &str) -> anyhow::Result<Vec<StepRecord>> {
            anyhow::bail!("unused")
        }
        fn put_agent_progress(&self, _record: &AgentProgressRecord) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn get_agent_progress(&self, _run_id: &str) -> anyhow::Result<Option<AgentProgressRecord>> {
            anyhow::bail!("unused")
        }
        async fn start_chat_turn(&self, _session_id: &str, _turn_id: &str) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        async fn finish_chat_turn(
            &self,
            _turn_id: &str,
            _status: &str,
            _error: Option<&str>,
        ) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        async fn interrupt_running_chat_turns(&self, _error: &str) -> anyhow::Result<usize> {
            anyhow::bail!("unused")
        }
        async fn interrupt_running_conversation_turns(
            &self,
            _error: &str,
        ) -> anyhow::Result<usize> {
            anyhow::bail!("unused")
        }
        fn put_shadow_iteration(&self, record: &ShadowIterationRecord) -> anyhow::Result<()> {
            self.records.lock().unwrap().push(record.clone());
            Ok(())
        }
        fn scan_shadow_iterations(
            &self,
            run_id: &str,
        ) -> anyhow::Result<Vec<ShadowIterationRecord>> {
            Ok(self
                .records
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.run_id == run_id)
                .cloned()
                .collect())
        }
    }

    #[test]
    fn shadow_iteration_round_trips_through_engine() {
        let lease = Arc::new(ShadowOnlyLease {
            records: Mutex::new(Vec::new()),
        });
        let engine = RunEngine::new(lease);

        let record = ShadowIterationRecord {
            run_id: "run-1".into(),
            iteration: 3,
            segment_digests: vec![
                SegmentDigestView {
                    kind: "goal".into(),
                    digest: [1u8; 32],
                },
                SegmentDigestView {
                    kind: "constraints".into(),
                    digest: [2u8; 32],
                },
            ],
            token_estimate_production: 100,
            token_estimate_shadow: Some(110),
            token_delta: Some(10),
            token_source: UsageSource::Heuristic,
            stable_prefix_digest: [7u8; 32],
            prefix_stable: miumiu_storage_contracts::PrefixStability::Stable,
            candidate_prefix: miumiu_storage_contracts::PrefixStability::Stable,
            compact_delta: 0,
            wc_revision: 42,
            wc_watermark: "wm".into(),
            memory_query_digest: None,
            memory_content_digest: Some([9u8; 32]),
            cache_status: CacheStatus::Hit,
            recorded_at_ms: 1_700_000_000_000,
            model_usage: None,
            ttft_ms: None,
            total_latency_ms: None,
            status: miumiu_storage_contracts::IterationStatus::Success,
        };
        engine.record_shadow_iteration(&record).unwrap();

        let loaded = engine.list_shadow_iterations("run-1").unwrap();
        assert_eq!(loaded.len(), 1);
        let got = &loaded[0];
        assert_eq!(got.iteration, 3);
        assert_eq!(got.token_delta, Some(10));
        assert_eq!(got.wc_revision, 42);
        assert_eq!(got.cache_status, CacheStatus::Hit);
        assert_eq!(got.segment_digests.len(), 2);
        assert_eq!(got.segment_digests[0].kind, "goal");
        assert_eq!(got.segment_digests[0].digest, [1u8; 32]);
        assert_eq!(got.memory_content_digest, Some([9u8; 32]));
        // No prompt body is carried on the record type by construction.
    }

    #[test]
    fn shadow_iteration_record_has_no_prompt_body_field() {
        // Compile-time guard: the record exposes only metadata fields. Serialize
        // a record and assert it never carries a free-text prompt slot.
        let record = ShadowIterationRecord {
            run_id: "r".into(),
            iteration: 0,
            segment_digests: vec![],
            token_estimate_production: 0,
            token_estimate_shadow: None,
            token_delta: None,
            token_source: UsageSource::Heuristic,
            stable_prefix_digest: [0u8; 32],
            prefix_stable: miumiu_storage_contracts::PrefixStability::Unavailable,
            candidate_prefix: miumiu_storage_contracts::PrefixStability::Unavailable,
            compact_delta: 0,
            wc_revision: 0,
            wc_watermark: String::new(),
            memory_query_digest: None,
            memory_content_digest: None,
            cache_status: CacheStatus::NotReported,
            recorded_at_ms: 0,
            model_usage: None,
            ttft_ms: None,
            total_latency_ms: None,
            status: miumiu_storage_contracts::IterationStatus::Success,
        };
        let json = serde_json::to_value(&record).unwrap();
        for forbidden in ["prompt", "messages", "authorization", "apiKey", "api_key"] {
            assert!(
                !json.as_object().unwrap().contains_key(forbidden),
                "ShadowIterationRecord leaked a content/credential field: {forbidden}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Nucleus plugin (migrated from root `src/composition/plugins.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin};

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Nucleus plugin publishing the [`RunEngine`] under [`RUNS`] and settling
/// incomplete executions at startup (both durable runs/steps and the native
/// context coordinator's interrupted operations).
pub struct RunPlugin;

#[async_trait::async_trait]
impl Plugin for RunPlugin {
    fn name(&self) -> &str {
        "miumiu.runs"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_store::STORE.name().to_string(),
                plugin_context::CONTEXT.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let store = ctx.service_key(plugin_store::STORE)?;
        let runs = Arc::new(RunEngine::new(store));
        let recovery = runs
            .recover_incomplete()
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        // Run status must be settled before native recovery examines dispatches.
        // This also repairs result projections and pending action completions.
        let native_recovery = ctx
            .service_key(plugin_context::CONTEXT)?
            .recover_interrupted()
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        if recovery.runs > 0
            || recovery.steps > 0
            || recovery.chat_turns > 0
            || recovery.conversation_turns > 0
            || native_recovery > 0
        {
            tracing::warn!(
                runs = recovery.runs,
                steps = recovery.steps,
                chat_turns = recovery.chat_turns,
                conversation_turns = recovery.conversation_turns,
                native_operations = native_recovery,
                "recovered incomplete executions"
            );
        }
        ctx.provide_key(RUNS, runs).await
    }
}
