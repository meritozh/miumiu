use crate::features::FeatureScopeId;
use crate::tools::{
    native::bind,
    registry::{ToolRegistration, ToolRegistry},
    types::Tool,
};
pub fn register_search_tools(
    registry: &ToolRegistry,
    scope: FeatureScopeId,
) -> anyhow::Result<Vec<ToolRegistration>> {
    search_tools()
        .into_iter()
        .map(|tool| registry.register_scoped(scope, tool))
        .collect()
}

pub use plugin_web::web_origin;
pub fn search_tools() -> Vec<Tool> {
    plugin_web::search_tools().into_iter().map(bind).collect()
}
pub(crate) fn scoped_search_tools(origins: std::collections::BTreeSet<String>) -> Vec<Tool> {
    plugin_web::scoped_search_tools(origins)
        .into_iter()
        .map(bind)
        .collect()
}
