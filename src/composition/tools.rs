//! Build the kernel's tool host and the skill catalog used by its prompt.
use crate::{
    skills::{self, SkillCatalog},
    tools::{
        host::SessionToolHost, implementations::search_tools::search_tools, registry::ToolRegistry,
        sandbox::Sandbox,
    },
};
use std::sync::Arc;

/// The MCP bridge reconciles into the same registry's global scope. Only
/// this host's own registrations are removed when it is dropped.
pub fn session_tools(
    registry: Arc<ToolRegistry>,
    policy: Arc<Sandbox>,
    skill_roots: &[String],
) -> anyhow::Result<(SessionToolHost, SkillCatalog)> {
    let (report, instructions) = skills::load_with_instructions(skill_roots);
    super::host::report_diagnostics(&report);
    let confines_processes = policy.confines_processes();
    let skills = SkillCatalog::new(report, confines_processes);
    let mut shared = search_tools();
    if !skills.packages.is_empty() {
        shared.push(instructions.tool());
        // Scripts run inside their package with the shared confinement
        // policy. Only file and shell handlers take the session workspace.
        if confines_processes {
            shared.extend(skills::script_tools(&skills.packages, &policy));
        }
    }
    Ok((SessionToolHost::new(registry, policy, shared)?, skills))
}

#[cfg(test)]
mod tests;
