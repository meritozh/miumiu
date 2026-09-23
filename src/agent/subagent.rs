//! Sub-agent registry — extracted to `plugin-agents` (Phase 4).
//!
//! Re-exported here so existing `crate::agent::subagent::*` paths keep working.

pub use plugin_agents::{
    SubAgentEvent, SubAgentHandle, SubAgentInfo, SubAgentRegistry, SubAgentStatus,
};
