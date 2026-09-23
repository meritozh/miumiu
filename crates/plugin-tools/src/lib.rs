//! Tool runtime host plugin.
//!
//! Owns the scoped tool registry, immutable execution snapshots, the bridge
//! from registry tools to rig's `ToolDyn`. The concrete builtin tool
//! implementations (file read/write, shell, web) have been extracted into
//! the `plugin-feature-*` crates (Phase 6a).
//!
//! Dependency boundary: depends on miumiu-contracts + miumiu-core +
//! miumiu-storage-contracts (for the `ToolTurnSink` lease) + rig-core + mmdb.
//! It does NOT depend on the root crate, the agent layer, or the context
//! coordinator (the latter reaches back through
//! `miumiu_storage_contracts::ToolTurnSink`).

pub mod registry;
pub mod rig_bridge;
pub mod types;

// Convenience re-exports for consumers that previously referenced
// `crate::tools::{registry, types, rig_bridge}`.
pub use registry::{ToolRegistration, ToolRegistry, ToolSetSnapshot};

/// Service key under which the scoped [`ToolRegistry`] is registered.
///
/// Re-exported by the root composition as `services::TOOLS`.
pub const TOOLS: nucleus_core::ServiceKey<ToolRegistry> =
    nucleus_core::ServiceKey::new("miumiu/tool-runtime");
pub use types::{
    DerivedToolOutput, GraphToolInvocationContext, Tool, ToolHandler, ToolInvocationContext,
    ToolResult,
};

// ---------------------------------------------------------------------------
// Nucleus plugin that installs the shared tool registry (migrated from root
// `src/composition/plugins.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::Arc;

use nucleus_core::{Context, Plugin};

/// Nucleus plugin publishing a fresh [`ToolRegistry`] under [`TOOLS`].
pub struct ToolRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for ToolRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.tool-runtime"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(TOOLS, Arc::new(ToolRegistry::new())).await
    }
}
