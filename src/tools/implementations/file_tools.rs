use crate::features::FeatureScopeId;
use crate::tools::sandbox::Sandbox;
use crate::tools::{
    native::bind,
    registry::{ToolRegistration, ToolRegistry},
    types::Tool,
};
use std::sync::Arc;
pub fn register_file_tools(
    registry: &ToolRegistry,
    scope: FeatureScopeId,
    sandbox: Arc<Sandbox>,
) -> anyhow::Result<Vec<ToolRegistration>> {
    file_tools(sandbox)
        .into_iter()
        .map(|tool| registry.register_scoped(scope, tool))
        .collect()
}

pub fn file_tools(sandbox: Arc<Sandbox>) -> Vec<Tool> {
    plugin_workspace::file_tools(sandbox)
        .into_iter()
        .map(bind)
        .collect()
}
