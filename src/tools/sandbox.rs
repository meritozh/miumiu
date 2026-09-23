//! Workspace jail and resource limits for filesystem-touching tools.
//!
//! The implementation was moved to the `plugin-sandbox` crate (Phase 2). This
//! module is now a re-export shim so existing `crate::tools::sandbox::*`
//! paths keep working unchanged.

pub use plugin_sandbox::*;
