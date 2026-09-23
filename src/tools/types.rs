//! Tool type system.
//!
//! The implementation was moved to the `plugin-tools` crate (Phase 2b). This
//! module is now a re-export shim so existing `crate::tools::types::*` paths
//! keep working unchanged.

pub use plugin_tools::types::*;
