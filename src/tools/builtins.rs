//! Builtin tool registration.
//!
//! Aggregates tool registration from each implementation module. Each module
//! creates complete `Tool` structs (schema + handler together) and registers
//! them directly.

use crate::features::FeatureScopeId;
use crate::tools::registry::{ToolRegistration, ToolRegistry};
use crate::tools::sandbox::Sandbox;
use std::sync::Arc;

/// Register all builtin tools: file tools + search tools.
///
/// The delegate tool is registered separately in `chat_runtime.rs` because it
/// needs runtime state (router, sub-agent registry) that isn't available yet.
pub fn register_builtin_tools(
    registry: &ToolRegistry,
    scope: FeatureScopeId,
    sandbox: Arc<Sandbox>,
) -> anyhow::Result<Vec<ToolRegistration>> {
    let mut registrations =
        super::implementations::file_tools::register_file_tools(registry, scope, sandbox.clone())?;
    registrations.extend(super::implementations::search_tools::register_search_tools(
        registry, scope,
    )?);
    registrations.push(super::implementations::shell_tools::register_shell_tools(
        registry, scope, sandbox,
    )?);
    Ok(registrations)
}
