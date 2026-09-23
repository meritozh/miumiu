//! Agent shared types — extracted to `plugin-agents` (Phase 4).
//!
//! `AgentRunBudget` / `AgentEvent` / `AgentTool` / `TokenUsage` live in
//! `miumiu-contracts`; `AgentConfig` moved with the agent layer. Re-exported
//! here so existing `crate::agent::types::*` paths keep working.

pub use plugin_agents::{AgentConfig, AgentEvent, AgentRunBudget, AgentTool, TokenUsage};
