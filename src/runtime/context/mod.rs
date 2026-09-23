//! Durable context coordination.
//!
//! The implementation was moved to the `plugin-context` crate (Phase 2c). This
//! module is now a re-export shim so existing `crate::runtime::context::*` paths
//! keep working unchanged. The integration tests moved into the
//! `plugin-context` crate (Phase 7c, task C3).

pub use plugin_context::window;
pub use plugin_context::*;
