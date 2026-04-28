use crate::agent::types::AgentTool;
use crate::tools::registry::ToolRegistry;

pub fn to_agent_tools(registry: &ToolRegistry) -> Vec<AgentTool> {
    registry
        .list_available()
        .iter()
        .map(|iface| AgentTool {
            name: iface.name.clone(),
            description: iface.description.clone(),
            parameters_schema: iface.input_schema.clone(),
        })
        .collect()
}
