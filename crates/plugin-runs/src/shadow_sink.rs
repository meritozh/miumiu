//! Production [`ShadowIterationSink`] assembly (feature B4 side-channel).
//!
//! This is the *only* concrete [`ShadowIterationSink`] wired in production. It
//! bridges the agent-loop side-channel onto two durable/observability handles
//! that exist only once the bundle is assembled:
//!
//! * [`plugin_runs::RunEngine`] — persists the metadata-only
//!   [`ShadowIterationRecord`] so shadow manifests can be replayed offline.
//!   Persistence failures are logged loudly and *returned*: the shadow channel
//!   must never silently drop a write, though the production loop still treats
//!   the error as non-fatal.
//! * [`plugin_metrics::Metrics`] — low-cardinality counters routed through the
//!   narrow [`miumiu_contracts::observability::ShadowMetricObserver`] seam
//!   (implemented by `Metrics` itself), keeping `plugin-context` free of any
//!   dependency on the concrete metrics type.
//!
//! It also emits a metadata-only [`plugin_trace::shadow_iteration_span`].
//!
//! Hard boundary (by construction, asserted by unit tests below): the persisted
//! record carries only digests / token counts / enum tokens. It never stores
//! prompt bodies, tool results, `Authorization` material, or API keys.

use std::sync::Arc;

use async_trait::async_trait;
use nucleus_core::{Context, Error, Plugin};

use crate::{RunEngine, RUNS};
use miumiu_contracts::observability::ShadowMetricObserver;
use miumiu_storage_contracts::ShadowIterationRecord;
use plugin_llm::{ShadowIterationSink, SHADOW_SINK};
use plugin_metrics::{Metrics, METRICS};

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// The production shadow-iteration sink. Holds concrete durable handles; it is
/// published under [`SHADOW_SINK`] as `Arc<dyn ShadowIterationSink>`.
pub struct BundleShadowSink {
    runs: Arc<RunEngine>,
    metrics: Arc<Metrics>,
}

impl BundleShadowSink {
    pub fn new(runs: Arc<RunEngine>, metrics: Arc<Metrics>) -> Self {
        Self { runs, metrics }
    }
}

/// Enum token for a prefix-availability value. `Unavailable` stays the string
/// `"unavailable"` — never collapsed to `false`/0 so "no comparison possible"
/// stays distinguishable from "Stable".
fn prefix_token(value: miumiu_storage_contracts::PrefixStability) -> &'static str {
    use miumiu_storage_contracts::PrefixStability::*;
    match value {
        Stable => "stable",
        Changed => "changed",
        Unavailable => "unavailable",
    }
}

/// Enum token for the per-dispatch cache status.
fn cache_token(value: miumiu_contracts::llm::CacheStatus) -> &'static str {
    use miumiu_contracts::llm::CacheStatus::*;
    match value {
        Hit => "hit",
        Miss => "miss",
        NotReported => "not_reported",
    }
}

impl ShadowIterationSink for BundleShadowSink {
    fn record_iteration(&self, record: ShadowIterationRecord) -> anyhow::Result<()> {
        // Pull the rich usage (if any) for metadata-only span fields. No prompt
        // body, tool result, or credential is attached — counts/enums only.
        let (model_id, provider_id, input_tokens, output_tokens, cached, reasoning) = record
            .model_usage
            .as_ref()
            .map(|u| {
                (
                    u.model_id.clone(),
                    u.provider_id.clone(),
                    u.tokens.input_tokens,
                    u.tokens.output_tokens,
                    u.tokens.cached_input_tokens,
                    u.tokens.reasoning_tokens,
                )
            })
            .unwrap_or_else(|| (String::new(), String::new(), 0, 0, None, None));

        // Metadata-only trace span around the persistence. Carries this
        // dispatch's own usage/status/ids; `Unavailable` survives as a string.
        let _enter = plugin_trace::shadow_iteration_span(
            record.iteration,
            &record.run_id,
            &model_id,
            &provider_id,
            cache_token(record.cache_status),
            prefix_token(record.prefix_stable),
            prefix_token(record.candidate_prefix),
            record.ttft_ms,
            record.total_latency_ms,
            input_tokens,
            output_tokens,
            cached,
            reasoning,
            record.token_delta,
        )
        .entered();

        // Persist the record. Log loudly and RETURN the error rather than
        // silently dropping it; the production loop decides whether to tolerate
        // the failure (it does — the shadow channel must never break a run).
        match self.runs.record_shadow_iteration(&record) {
            Ok(()) => Ok(()),
            Err(error) => {
                tracing::warn!(error = %error, "shadow iteration persistence failed (non-fatal)");
                Err(error)
            }
        }
    }

    fn observe_metric(&self, name: &str, value: f64, labels: &[(String, String)]) {
        // Labels are low-cardinality section/enum tokens by contract; the
        // narrow `ShadowMetricObserver` surface carries no labels (they are
        // dropped here, matching the prior adapter behavior) and `Metrics`
        // maps a fixed allow-list of metric names.
        let _ = labels;
        ShadowMetricObserver::observe(&*self.metrics, name, value);
    }
}

/// Nucleus plugin that builds the [`BundleShadowSink`] from the durable
/// [`RunEngine`] + shared [`Metrics`] and publishes it under [`SHADOW_SINK`].
pub struct BundleShadowSinkPlugin;

#[async_trait]
impl Plugin for BundleShadowSinkPlugin {
    fn name(&self) -> &str {
        "miumiu.shadow-sink"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        DEPENDENCIES.get_or_init(|| vec![RUNS.name().to_string(), METRICS.name().to_string()])
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let runs = ctx.service_key(RUNS)?;
        let metrics = ctx.service_key(METRICS)?;
        let sink = Arc::new(BundleShadowSink::new(runs, metrics));
        ctx.provide_key(SHADOW_SINK, sink as Arc<dyn ShadowIterationSink>)
            .await
            .map_err(|error| apply_error(self.name(), error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::llm::{CacheStatus, UsageSource};
    use miumiu_contracts::prompts::SegmentDigestView;
    use miumiu_storage_contracts::run::RunStoreLease;
    use std::sync::Mutex;

    /// Minimal in-memory lease that only stores shadow iterations; the other
    /// `RunStoreLease` methods are unused here.
    struct ShadowOnlyLease {
        records: Mutex<Vec<ShadowIterationRecord>>,
    }

    #[async_trait::async_trait]
    impl RunStoreLease for ShadowOnlyLease {
        fn put_run(&self, _record: &miumiu_storage_contracts::RunRecord) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn get_run(
            &self,
            _run_id: &str,
        ) -> anyhow::Result<Option<miumiu_storage_contracts::RunRecord>> {
            anyhow::bail!("unused")
        }
        fn scan_runs(&self) -> anyhow::Result<Vec<miumiu_storage_contracts::RunRecord>> {
            anyhow::bail!("unused")
        }
        fn put_step(&self, _step: &miumiu_storage_contracts::StepRecord) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn scan_steps(&self) -> anyhow::Result<Vec<miumiu_storage_contracts::StepRecord>> {
            anyhow::bail!("unused")
        }
        fn scan_steps_prefixed(
            &self,
            _prefix: &str,
        ) -> anyhow::Result<Vec<miumiu_storage_contracts::StepRecord>> {
            anyhow::bail!("unused")
        }
        fn put_agent_progress(
            &self,
            _record: &miumiu_storage_contracts::AgentProgressRecord,
        ) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn get_agent_progress(
            &self,
            _run_id: &str,
        ) -> anyhow::Result<Option<miumiu_storage_contracts::AgentProgressRecord>> {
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

    fn sample_record() -> ShadowIterationRecord {
        ShadowIterationRecord {
            run_id: "run-bundle".into(),
            iteration: 2,
            segment_digests: vec![SegmentDigestView {
                kind: "goal".into(),
                digest: [3u8; 32],
            }],
            token_estimate_production: 100,
            token_estimate_shadow: Some(104),
            token_delta: Some(4),
            token_source: UsageSource::Heuristic,
            stable_prefix_digest: [9u8; 32],
            prefix_stable: miumiu_storage_contracts::PrefixStability::Stable,
            candidate_prefix: miumiu_storage_contracts::PrefixStability::Stable,
            compact_delta: 0,
            wc_revision: 7,
            wc_watermark: "7:abc".into(),
            memory_query_digest: None,
            memory_content_digest: None,
            cache_status: CacheStatus::Hit,
            recorded_at_ms: 1,
            model_usage: None,
            ttft_ms: None,
            total_latency_ms: None,
            status: miumiu_storage_contracts::IterationStatus::Success,
        }
    }

    #[test]
    fn record_iteration_persists_through_run_engine() {
        let lease = Arc::new(ShadowOnlyLease {
            records: Mutex::new(Vec::new()),
        });
        let runs = Arc::new(RunEngine::new(lease));
        let metrics = Arc::new(Metrics::new());
        let sink = BundleShadowSink::new(runs.clone(), metrics);

        sink.record_iteration(sample_record()).unwrap();

        let stored = runs.list_shadow_iterations("run-bundle").unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].iteration, 2);
        assert_eq!(stored[0].wc_revision, 7);
        assert_eq!(stored[0].token_delta, Some(4));
        // No prompt body is carried on the record type by construction.
    }

    #[test]
    fn shadow_iterations_survive_store_reopen_on_real_runtime_store() {
        use plugin_store::RuntimeStore;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime");
        let record = sample_record();

        // First store instance: write through the real production sink stack
        // (RunEngine -> RuntimeStore, no in-memory mock).
        {
            let store = Arc::new(RuntimeStore::open(&path).unwrap());
            let runs = Arc::new(RunEngine::new(store));
            let metrics = Arc::new(Metrics::new());
            let sink = BundleShadowSink::new(runs.clone(), metrics);
            sink.record_iteration(record.clone()).unwrap();
            let stored = runs.list_shadow_iterations("run-bundle").unwrap();
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0], record);
        }

        // Close the store, reopen from the same on-disk path, and read back.
        let reopened = Arc::new(RuntimeStore::open(&path).unwrap());
        let reopened_runs = Arc::new(RunEngine::new(reopened));
        let loaded = reopened_runs.list_shadow_iterations("run-bundle").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], record);
        assert_eq!(loaded[0].iteration, 2);
        assert_eq!(loaded[0].wc_revision, 7);
        assert_eq!(loaded[0].token_delta, Some(4));
    }

    #[test]
    fn observe_metric_routes_into_metrics_counters() {
        let lease = Arc::new(ShadowOnlyLease {
            records: Mutex::new(Vec::new()),
        });
        let runs = Arc::new(RunEngine::new(lease));
        let metrics = Arc::new(Metrics::new());
        let sink = BundleShadowSink::new(runs, metrics.clone());

        sink.observe_metric("llm.cache.hit", 1.0, &[]);
        sink.observe_metric("llm.cache.miss", 1.0, &[]);
        sink.observe_metric("shadow.planner.tokens.delta", 7.0, &[]);

        let snap = metrics.snapshot();
        assert_eq!(snap.cache_hits, 1);
        assert_eq!(snap.cache_misses, 1);
        assert_eq!(snap.shadow_token_delta.count, 1);
    }

    #[test]
    fn persisted_record_has_no_secret_or_prompt_fields() {
        let record = sample_record();
        let json = serde_json::to_value(&record).unwrap();
        for forbidden in ["prompt", "messages", "authorization", "apiKey", "api_key"] {
            assert!(
                !json.as_object().unwrap().contains_key(forbidden),
                "shadow record leaked field: {forbidden}"
            );
        }
    }
}
