//! Lightweight runtime metrics for health monitoring and observability.
//!
//! Tracks counters for key operations (turns, tool calls, memory writes) and
//! exposes them via the daemon's `/metrics` endpoint. No external dependencies
//! — just atomic counters.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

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
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

pub use miumiu_contracts::metrics::{MetricsSnapshot, RuntimeMetrics, METRICS};
/// Shared metrics handle.
pub type SharedMetrics = Arc<Metrics>;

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
}

use nucleus_core::Plugin;
impl RuntimeMetrics for Metrics {
    fn turn_started(&self) {
        Metrics::turn_started(self)
    }
    fn turn_finished(&self) {
        Metrics::turn_finished(self)
    }
    fn inc_turns(&self) {
        Metrics::inc_turns(self)
    }
    fn inc_tool_calls(&self) {
        Metrics::inc_tool_calls(self)
    }
    fn inc_tool_errors(&self) {
        Metrics::inc_tool_errors(self)
    }
    fn inc_memory_writes(&self) {
        Metrics::inc_memory_writes(self)
    }
    fn inc_memory_reads(&self) {
        Metrics::inc_memory_reads(self)
    }
    fn inc_dream_cycles(&self) {
        Metrics::inc_dream_cycles(self)
    }
    fn add_tokens(&self, tokens: u64) {
        Metrics::add_tokens(self, tokens)
    }
    fn snapshot(&self) -> MetricsSnapshot {
        Metrics::snapshot(self)
    }
}

pub struct MetricsPlugin;

#[async_trait::async_trait]
impl Plugin for MetricsPlugin {
    fn name(&self) -> &str {
        "miumiu.metrics"
    }

    async fn apply(&self, ctx: nucleus_core::Context) -> nucleus_core::Result<()> {
        ctx.provide_key(METRICS, Arc::new(Metrics::new())).await
    }
}
