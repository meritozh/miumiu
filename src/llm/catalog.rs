//! Model catalog.
//!
//! Moved into `plugin-llm` (Phase 7c). Re-exported here so existing
//! `crate::llm::catalog::*` paths keep working for the daemon/CLI/TUI wiring.

pub use plugin_llm::catalog::*;
