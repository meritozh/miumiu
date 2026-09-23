//! Agent model/tool-loop wrapper — extracted to `plugin-agents` (Phase 4).
//!
//! Re-exported here so existing `crate::agent::core::*` paths keep working.

pub use plugin_agents::{Agent, AgentHistorySnapshot, AgentTurn};
