//! Bridge between `ToolRegistry` and rig's `ToolDyn` trait.
//!
//! The implementation was moved to the `plugin-tools` crate (Phase 2b). This
//! module is now a re-export shim so existing `crate::tools::rig_bridge::*`
//! paths keep working unchanged.

pub use plugin_tools::rig_bridge::*;
