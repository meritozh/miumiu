//! Re-exports for the extracted `plugin-metrics` crate.
//!
//! The concrete `Metrics` / `MetricsSnapshot` / `SharedMetrics` types and the
//! `MetricsPlugin` now live in `crates/plugin-metrics`. This module keeps the
//! historical `crate::runtime::metrics::*` path working so call sites across
//! the root package do not have to be touched in this phase.

pub use plugin_metrics::{Metrics, MetricsPlugin, MetricsSnapshot, SharedMetrics, METRICS};
