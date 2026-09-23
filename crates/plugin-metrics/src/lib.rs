//! Lightweight runtime metrics for health monitoring and observability.
//!
//! Tracks counters for key operations (turns, tool calls, memory writes) and
//! exposes them via the daemon's `/metrics` endpoint. No external dependencies
//! — just atomic counters.
//!
//! This crate also owns the `miumiu.metrics` nucleus `Plugin` and the
//! `ServiceKey<Metrics>` that the rest of the workspace uses to look the
//! shared handle up from the nucleus `Context`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use nucleus_core::{Context, Plugin, ServiceKey};

use miumiu_contracts::llm::CacheStatus;
use miumiu_contracts::observability::ShadowMetricObserver;

/// Service key under which the shared [`Metrics`] handle is registered.
pub const METRICS: ServiceKey<Metrics> = ServiceKey::new("miumiu/metrics");

/// A fixed-bucket histogram with lock-free atomic counters. Buckets are
/// defined by their inclusive upper bounds (sorted ascending); observations
/// above the largest bound fall into an implicit `+inf` bucket that is still
/// counted in the total but has no labeled row.
///
/// This is intentionally tiny: no percentiles, no windowing — enough to
/// export a coarse distribution (e.g. shadow token deltas) at `/metrics`.
#[derive(Debug)]
pub struct Histogram {
    buckets: Vec<(f64, AtomicU64)>,
    sum: AtomicU64,
    count: AtomicU64,
}

impl Histogram {
    /// Build a histogram over the given (unsorted is fine) upper bounds.
    pub fn new(mut upper_bounds: Vec<f64>) -> Self {
        upper_bounds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Self {
            buckets: upper_bounds
                .into_iter()
                .map(|bound| (bound, AtomicU64::new(0)))
                .collect(),
            sum: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }

    /// Record one observation. Negatives are clipped to zero for the running
    /// sum (bucket placement still uses the signed value).
    pub fn observe(&self, value: f64) {
        for (bound, count) in &self.buckets {
            if value <= *bound {
                count.fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        self.sum.fetch_add(value.max(0.0) as u64, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> HistogramSnapshot {
        HistogramSnapshot {
            buckets: self
                .buckets
                .iter()
                .map(|(bound, count)| (format!("<={bound:?}"), count.load(Ordering::Relaxed)))
                .collect(),
            sum: self.sum.load(Ordering::Relaxed),
            count: self.count.load(Ordering::Relaxed),
        }
    }
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// A point-in-time histogram snapshot, JSON-serializable.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HistogramSnapshot {
    /// `(bucket upper-bound label, count)`.
    pub buckets: Vec<(String, u64)>,
    pub sum: u64,
    pub count: u64,
}

/// Atomic counters for runtime metrics. Cheap to clone (Arc internally).
#[derive(Debug)]
pub struct Metrics {
    started_at: Instant,
    pub turns_processed: AtomicU64,
    pub tool_calls: AtomicU64,
    pub tool_errors: AtomicU64,
    pub memory_writes: AtomicU64,
    pub memory_reads: AtomicU64,
    pub dream_cycles: AtomicU64,
    pub tokens_used: AtomicU64,
    /// Number of turns currently in flight (started but not yet completed).
    pub active_turns: AtomicU64,
    /// Shadow-planner token-delta distribution (shadow - production estimate).
    pub shadow_token_delta: Histogram,
    /// Shadow-planner prefix stability observations (consecutive production).
    pub shadow_prefix_stable: AtomicU64,
    pub shadow_prefix_changes: AtomicU64,
    /// Consecutive-production prefix samples with no prior request (first
    /// dispatch). Kept separate so "unavailable" never folds into stable.
    pub shadow_prefix_unavailable: AtomicU64,
    /// Candidate-vs-production prefix stability observations.
    pub shadow_candidate_prefix_stable: AtomicU64,
    pub shadow_candidate_prefix_changed: AtomicU64,
    pub shadow_candidate_prefix_unavailable: AtomicU64,
    /// Shadow iteration persistence failures (independent, observable).
    pub shadow_record_write_failures: AtomicU64,
    /// Per-dispatch TTFT and total-latency histograms.
    pub ttft_ms: Histogram,
    pub latency_ms: Histogram,
    /// LLM prompt-cache status counters (kept separate: hit != miss != unknown).
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub cache_not_reported: AtomicU64,
    /// Provider-reported cached input / reasoning token totals.
    pub cached_input_tokens_total: AtomicU64,
    pub reasoning_tokens_total: AtomicU64,
}

impl Metrics {
    /// Create a new metrics instance with all counters at zero.
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            turns_processed: AtomicU64::new(0),
            tool_calls: AtomicU64::new(0),
            tool_errors: AtomicU64::new(0),
            memory_writes: AtomicU64::new(0),
            memory_reads: AtomicU64::new(0),
            dream_cycles: AtomicU64::new(0),
            tokens_used: AtomicU64::new(0),
            active_turns: AtomicU64::new(0),
            shadow_token_delta: Histogram::new(vec![
                -1000.0, -100.0, -10.0, 0.0, 10.0, 100.0, 1000.0,
            ]),
            shadow_prefix_stable: AtomicU64::new(0),
            shadow_prefix_changes: AtomicU64::new(0),
            shadow_prefix_unavailable: AtomicU64::new(0),
            shadow_candidate_prefix_stable: AtomicU64::new(0),
            shadow_candidate_prefix_changed: AtomicU64::new(0),
            shadow_candidate_prefix_unavailable: AtomicU64::new(0),
            shadow_record_write_failures: AtomicU64::new(0),
            ttft_ms: Histogram::new(vec![10.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0]),
            latency_ms: Histogram::new(vec![100.0, 500.0, 1000.0, 2500.0, 5000.0, 10_000.0]),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            cache_not_reported: AtomicU64::new(0),
            cached_input_tokens_total: AtomicU64::new(0),
            reasoning_tokens_total: AtomicU64::new(0),
        }
    }

    /// Uptime in seconds since metrics were created.
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Increment a counter by 1.
    pub fn inc_turns(&self) {
        self.turns_processed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_tool_calls(&self) {
        self.tool_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_tool_errors(&self) {
        self.tool_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_memory_writes(&self) {
        self.memory_writes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_memory_reads(&self) {
        self.memory_reads.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_dream_cycles(&self) {
        self.dream_cycles.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_tokens(&self, n: u64) {
        self.tokens_used.fetch_add(n, Ordering::Relaxed);
    }

    /// Mark a turn as started (increment active count).
    pub fn turn_started(&self) {
        self.active_turns.fetch_add(1, Ordering::Relaxed);
    }

    /// Mark a turn as finished (decrement active count).
    pub fn turn_finished(&self) {
        self.active_turns.fetch_sub(1, Ordering::Relaxed);
    }

    /// Current number of in-flight turns.
    pub fn active_turns(&self) -> u64 {
        self.active_turns.load(Ordering::Relaxed)
    }

    /// Record a shadow-planner token-delta observation.
    pub fn observe_shadow_token_delta(&self, delta: f64) {
        self.shadow_token_delta.observe(delta);
    }

    /// Count a stable shadow prefix (goal + constraints unchanged).
    pub fn inc_shadow_prefix_stable(&self) {
        self.shadow_prefix_stable.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a shadow prefix change.
    pub fn inc_shadow_prefix_changed(&self) {
        self.shadow_prefix_changes.fetch_add(1, Ordering::Relaxed);
    }

    /// Fold a cache-status observation into the hit/miss/not-reported counters.
    /// The three states are never merged.
    pub fn record_cache_status(&self, status: CacheStatus) {
        match status {
            CacheStatus::Hit => {
                self.cache_hits.fetch_add(1, Ordering::Relaxed);
            }
            CacheStatus::Miss => {
                self.cache_misses.fetch_add(1, Ordering::Relaxed);
            }
            CacheStatus::NotReported => {
                self.cache_not_reported.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Add provider-reported cached input tokens to the running total.
    pub fn add_cached_input_tokens(&self, n: u64) {
        self.cached_input_tokens_total
            .fetch_add(n, Ordering::Relaxed);
    }

    /// Add provider-reported reasoning tokens to the running total.
    pub fn add_reasoning_tokens(&self, n: u64) {
        self.reasoning_tokens_total.fetch_add(n, Ordering::Relaxed);
    }

    /// Export all metrics as a JSON-serializable snapshot.
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            uptime_secs: self.uptime_secs(),
            turns_processed: self.turns_processed.load(Ordering::Relaxed),
            tool_calls: self.tool_calls.load(Ordering::Relaxed),
            tool_errors: self.tool_errors.load(Ordering::Relaxed),
            memory_writes: self.memory_writes.load(Ordering::Relaxed),
            memory_reads: self.memory_reads.load(Ordering::Relaxed),
            dream_cycles: self.dream_cycles.load(Ordering::Relaxed),
            tokens_used: self.tokens_used.load(Ordering::Relaxed),
            active_turns: self.active_turns.load(Ordering::Relaxed),
            shadow_token_delta: self.shadow_token_delta.snapshot(),
            shadow_prefix_stable: self.shadow_prefix_stable.load(Ordering::Relaxed),
            shadow_prefix_changes: self.shadow_prefix_changes.load(Ordering::Relaxed),
            shadow_prefix_unavailable: self.shadow_prefix_unavailable.load(Ordering::Relaxed),
            shadow_candidate_prefix_stable: self
                .shadow_candidate_prefix_stable
                .load(Ordering::Relaxed),
            shadow_candidate_prefix_changed: self
                .shadow_candidate_prefix_changed
                .load(Ordering::Relaxed),
            shadow_candidate_prefix_unavailable: self
                .shadow_candidate_prefix_unavailable
                .load(Ordering::Relaxed),
            shadow_record_write_failures: self.shadow_record_write_failures.load(Ordering::Relaxed),
            ttft_ms: self.ttft_ms.snapshot(),
            latency_ms: self.latency_ms.snapshot(),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            cache_not_reported: self.cache_not_reported.load(Ordering::Relaxed),
            cached_input_tokens_total: self.cached_input_tokens_total.load(Ordering::Relaxed),
            reasoning_tokens_total: self.reasoning_tokens_total.load(Ordering::Relaxed),
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl ShadowMetricObserver for Metrics {
    /// Route a fixed allow-list of low-cardinality shadow/LLM metric names onto
    /// the concrete counters. This is the adapter that used to live as
    /// `MetricsShadowSink` in `plugin-context`; it moves here so the ordinary
    /// plugin does not depend on the metrics plugin's concrete type.
    ///
    /// Dimension control: only the names below are mapped. Labels are not part
    /// of the narrow trait surface (the caller drops them) so section names /
    /// enum tokens never reach a labeled counter. High-cardinality values
    /// (session ids, run ids, digests) are never passed in by the planner and
    /// must never become a metric label.
    fn observe(&self, name: &str, value: f64) {
        match name {
            "shadow.planner.tokens.delta" => {
                self.observe_shadow_token_delta(value);
            }
            "shadow.planner.prefix.stable" => {
                if value > 0.0 {
                    self.inc_shadow_prefix_stable();
                }
            }
            "shadow.planner.prefix.changed" => {
                if value > 0.0 {
                    self.inc_shadow_prefix_changed();
                }
            }
            "shadow.planner.prefix.unavailable" => {
                if value > 0.0 {
                    self.shadow_prefix_unavailable
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            "shadow.planner.candidate_prefix.stable" => {
                if value > 0.0 {
                    self.shadow_candidate_prefix_stable
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            "shadow.planner.candidate_prefix.changed" => {
                if value > 0.0 {
                    self.shadow_candidate_prefix_changed
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            "shadow.planner.candidate_prefix.unavailable" => {
                if value > 0.0 {
                    self.shadow_candidate_prefix_unavailable
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            "shadow.record.write_failure" => {
                if value > 0.0 {
                    self.shadow_record_write_failures
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            "llm.ttft_ms" => self.ttft_ms.observe(value),
            "llm.latency_ms" => self.latency_ms.observe(value),
            "llm.cached_input_tokens" => self.add_cached_input_tokens(value as u64),
            "llm.reasoning_tokens" => self.add_reasoning_tokens(value as u64),
            "llm.cache.hit" => self.record_cache_status(CacheStatus::Hit),
            "llm.cache.miss" => self.record_cache_status(CacheStatus::Miss),
            "llm.cache.not_reported" => self.record_cache_status(CacheStatus::NotReported),
            _ => {}
        }
    }
}

/// A point-in-time snapshot of all metrics, suitable for JSON serialization.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MetricsSnapshot {
    pub uptime_secs: u64,
    pub turns_processed: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub memory_writes: u64,
    pub memory_reads: u64,
    pub dream_cycles: u64,
    pub tokens_used: u64,
    pub active_turns: u64,
    pub shadow_token_delta: HistogramSnapshot,
    pub shadow_prefix_stable: u64,
    pub shadow_prefix_changes: u64,
    pub shadow_prefix_unavailable: u64,
    pub shadow_candidate_prefix_stable: u64,
    pub shadow_candidate_prefix_changed: u64,
    pub shadow_candidate_prefix_unavailable: u64,
    pub shadow_record_write_failures: u64,
    pub ttft_ms: HistogramSnapshot,
    pub latency_ms: HistogramSnapshot,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_not_reported: u64,
    pub cached_input_tokens_total: u64,
    pub reasoning_tokens_total: u64,
}

/// Shared metrics handle.
pub type SharedMetrics = Arc<Metrics>;

/// Nucleus plugin that installs a fresh [`Metrics`] handle under [`METRICS`].
pub struct MetricsPlugin;

#[async_trait::async_trait]
impl Plugin for MetricsPlugin {
    fn name(&self) -> &str {
        "miumiu.metrics"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(METRICS, Arc::new(Metrics::new())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_start_at_zero() {
        let m = Metrics::new();
        assert_eq!(m.turns_processed.load(Ordering::Relaxed), 0);
        assert_eq!(m.tool_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn inc_and_snapshot() {
        let m = Metrics::new();
        m.inc_turns();
        m.inc_turns();
        m.inc_tool_calls();
        m.inc_tool_errors();
        m.add_tokens(42);

        let s = m.snapshot();
        assert_eq!(s.turns_processed, 2);
        assert_eq!(s.tool_calls, 1);
        assert_eq!(s.tool_errors, 1);
        assert_eq!(s.tokens_used, 42);
    }

    #[test]
    fn uptime_increases() {
        let m = Metrics::new();
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(m.uptime_secs() < 60); // shouldn't be huge in tests
    }

    #[test]
    fn cache_status_three_states_never_merge() {
        let m = Metrics::new();
        m.record_cache_status(CacheStatus::Hit);
        m.record_cache_status(CacheStatus::Hit);
        m.record_cache_status(CacheStatus::Miss);
        m.record_cache_status(CacheStatus::NotReported);

        let s = m.snapshot();
        assert_eq!(s.cache_hits, 2);
        assert_eq!(s.cache_misses, 1);
        assert_eq!(s.cache_not_reported, 1);
    }

    #[test]
    fn cached_and_reasoning_totals_accumulate() {
        let m = Metrics::new();
        m.add_cached_input_tokens(40);
        m.add_cached_input_tokens(5);
        m.add_reasoning_tokens(12);

        let s = m.snapshot();
        assert_eq!(s.cached_input_tokens_total, 45);
        assert_eq!(s.reasoning_tokens_total, 12);
    }

    #[test]
    fn shadow_prefix_counters() {
        let m = Metrics::new();
        m.inc_shadow_prefix_stable();
        m.inc_shadow_prefix_stable();
        m.inc_shadow_prefix_changed();
        let s = m.snapshot();
        assert_eq!(s.shadow_prefix_stable, 2);
        assert_eq!(s.shadow_prefix_changes, 1);
    }

    #[test]
    fn histogram_buckets_and_count() {
        let h = Histogram::new(vec![-100.0, 0.0, 100.0]);
        h.observe(-50.0); // <= 0 bucket
        h.observe(50.0); // <= 100 bucket
        h.observe(200.0); // beyond largest bound -> no labeled bucket
        let snap = h.snapshot();
        assert_eq!(snap.count, 3);
        // Two of the three landed in labeled buckets.
        let labeled: u64 = snap.buckets.iter().map(|(_, c)| *c).sum();
        assert_eq!(labeled, 2);
    }

    #[test]
    fn shadow_token_delta_histogram_records() {
        let m = Metrics::new();
        m.observe_shadow_token_delta(5.0);
        m.observe_shadow_token_delta(500.0);
        let s = m.snapshot();
        assert_eq!(s.shadow_token_delta.count, 2);
    }

    #[test]
    fn shadow_metric_observer_routes_names_to_counters() {
        use miumiu_contracts::observability::ShadowMetricObserver;
        let m = Metrics::new();
        m.observe("shadow.planner.tokens.delta", 7.0);
        m.observe("shadow.planner.prefix.stable", 1.0);
        m.observe("shadow.planner.prefix.changed", 1.0);
        m.observe("llm.cache.hit", 1.0);
        m.observe("llm.cache.miss", 1.0);
        m.observe("llm.cache.miss", 1.0);
        m.observe("llm.cache.not_reported", 1.0);
        // Unknown names are dropped.
        m.observe("shadow.planner.sections.added", 3.0);

        let s = m.snapshot();
        assert_eq!(s.shadow_token_delta.count, 1);
        assert_eq!(s.shadow_prefix_stable, 1);
        assert_eq!(s.shadow_prefix_changes, 1);
        assert_eq!(s.cache_hits, 1);
        assert_eq!(s.cache_misses, 2);
        assert_eq!(s.cache_not_reported, 1);
    }

    #[test]
    fn shadow_metric_observe_ignores_zero_prefix_flags() {
        use miumiu_contracts::observability::ShadowMetricObserver;
        let m = Metrics::new();
        // A 0.0 value must NOT increment a boolean-ish prefix counter.
        m.observe("shadow.planner.prefix.stable", 0.0);
        m.observe("shadow.planner.prefix.changed", 0.0);
        let s = m.snapshot();
        assert_eq!(s.shadow_prefix_stable, 0);
        assert_eq!(s.shadow_prefix_changes, 0);
    }
}
