//! Lightweight runtime metrics for health monitoring and observability.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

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
}

#[derive(Debug)]
pub struct Metrics {
    started_at: Instant,
    pub turns_processed: AtomicU64,
    pub active_turns: AtomicU64,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            turns_processed: AtomicU64::new(0),
            active_turns: AtomicU64::new(0),
        }
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    pub fn inc_turns(&self) {
        self.turns_processed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn turn_started(&self) {
        self.active_turns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn turn_finished(&self) {
        self.active_turns.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            uptime_secs: self.uptime_secs(),
            turns_processed: self.turns_processed.load(Ordering::Relaxed),
            tool_calls: 0,
            tool_errors: 0,
            memory_writes: 0,
            memory_reads: 0,
            dream_cycles: 0,
            tokens_used: 0,
            active_turns: self.active_turns.load(Ordering::Relaxed),
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_snapshot_and_uptime() {
        let m = Metrics::new();
        assert_eq!(m.turns_processed.load(Ordering::Relaxed), 0);
        m.turn_started();
        m.inc_turns();
        m.inc_turns();
        let s = m.snapshot();
        assert_eq!((s.turns_processed, s.active_turns), (2, 1));
        m.turn_finished();
        assert_eq!(m.snapshot().active_turns, 0);
        assert!(m.uptime_secs() < 60);
    }
}
