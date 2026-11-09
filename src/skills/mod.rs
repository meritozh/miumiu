use crate::features::FeatureScopeId;
use crate::tools::registry::{ToolRegistration, ToolRegistry};
pub use plugin_skills::*;
pub fn register_skill_tools(
    packages: &[SkillPackage],
    registry: &ToolRegistry,
    scope: FeatureScopeId,
) -> anyhow::Result<Vec<ToolRegistration>> {
    plugin_skills::script_tools(packages)
        .into_iter()
        .map(|t| registry.register_scoped(scope, crate::tools::native::bind(t)))
        .collect()
}
