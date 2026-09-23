//! MCP client manager — extracted to `plugin-feature-mcp` (Phase 6c).
//!
//! Re-exported here so existing `crate::mcp::client::*` paths keep working,
//! including the re-exported `mcp_config` DTOs and persisted MCP DTOs.

pub use plugin_feature_mcp::client::*;
