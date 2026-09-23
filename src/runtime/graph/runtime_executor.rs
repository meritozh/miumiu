//! Graph leaf-node executor.
//!
//! The implementation was moved to the `plugin-graph` crate (Phase 7a). This
//! module keeps the historical `crate::runtime::graph::runtime_executor::*`
//! paths working for the root composition layer and integration tests.

pub use plugin_graph::runtime_executor::*;
pub use plugin_graph::RuntimeGraphExecutor;
