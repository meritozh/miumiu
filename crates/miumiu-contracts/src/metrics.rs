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

pub trait RuntimeMetrics: Send + Sync {
    fn turn_started(&self);
    fn turn_finished(&self);
    fn inc_turns(&self);
    fn inc_tool_calls(&self);
    fn inc_tool_errors(&self);
    fn inc_memory_writes(&self);
    fn inc_memory_reads(&self);
    fn inc_dream_cycles(&self);
    fn add_tokens(&self, tokens: u64);
    fn uptime_secs(&self) -> u64 {
        self.snapshot().uptime_secs
    }
    fn active_turns(&self) -> u64 {
        self.snapshot().active_turns
    }
    fn snapshot(&self) -> MetricsSnapshot;
}
pub const METRICS: nucleus_core::ServiceKey<dyn RuntimeMetrics> =
    nucleus_core::ServiceKey::new("miumiu/metrics");
