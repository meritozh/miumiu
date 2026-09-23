//! Application configuration parsing, validation, and paths.
//!
//! The implementation was moved to the `plugin-config` crate (Phase 2). This
//! module is now a re-export shim so existing `crate::runtime::config::*`
//! paths keep working unchanged.

pub use plugin_config::*;
