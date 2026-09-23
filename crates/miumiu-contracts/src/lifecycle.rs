//! Lifecycle contracts: plugin lifecycle coordination, startup readiness.

/// Marker for plugins that perform recovery/initialization in apply().
/// Nucleus inject DAG guarantees ordering; no separate runtime-ready plugin.
pub trait LifecycleManaged: Send + Sync {}
