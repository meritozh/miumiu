//! Observability contracts: log, metrics, trace, tasks.

use nucleus_core::ServiceKey;

pub static METRICS: ServiceKey<dyn MetricsService> = ServiceKey::new("miumiu/metrics");
pub static TASKS: ServiceKey<dyn TaskService> = ServiceKey::new("miumiu/tasks");
pub static LOG_SINK: ServiceKey<dyn LogSink> = ServiceKey::new("miumiu/log-sink");

use async_trait::async_trait;

#[async_trait]
pub trait MetricsService: Send + Sync {
    // Placeholder — Metrics counters accessor
}

#[async_trait]
pub trait TaskService: Send + Sync {
    // Placeholder — TaskBroker accessor
}

/// Releasable log sink/filter layer. Registered via Nucleus effect;
/// global tracing subscriber is installed once at binary bootstrap
/// (irreversible, not managed by this trait).
pub trait LogSink: Send + Sync {
    // Placeholder
}

/// Narrow observation seam for shadow-planner / LLM metrics.
///
/// This is the decoupling boundary: business plugins (e.g. the shadow planner
/// in `plugin-context`) route low-cardinality observations through a
/// `dyn ShadowMetricObserver` instead of depending on the concrete
/// `plugin-metrics::Metrics` type. Implementations receive only a metric name
/// and a numeric value — **no labels, no prompt bodies, no credentials**.
/// High-cardinality values (run ids, digests, session ids) must never be
/// passed in by callers and are not part of this surface.
pub trait ShadowMetricObserver: Send + Sync {
    /// Observe one scalar metric. `name` is a fixed low-cardinality dotted key
    /// (e.g. `"llm.cache.hit"`, `"shadow.planner.tokens.delta"`); unknown
    /// names are ignored by the implementation.
    fn observe(&self, name: &str, value: f64);
}
