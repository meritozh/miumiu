//! Feature profiles are the sole source of agent capability scope.

pub use crate::{
    FeatureId, FeatureInstance, FeatureInstanceId, FeatureProfile, FeatureProfileError,
    FeatureScopeId, FeatureSnapshot,
};

pub const WORKSPACE_READ: &str = "workspace/read";
pub const WORKSPACE_WRITE: &str = "workspace/write";
pub const PROCESS_SHELL: &str = "process/shell";
pub const NETWORK_WEB: &str = "network/web";
pub const KNOWLEDGE_MEMORY: &str = "knowledge/memory";
pub const EXTENSION_SKILLS: &str = "extension/skills";
pub const EXTENSION_MCP: &str = "extension/mcp";
pub const ORCHESTRATION_DELEGATE: &str = "orchestration/delegate";
pub const ORCHESTRATION_WORKFLOW: &str = "orchestration/workflow";
pub const ORCHESTRATION_WORK: &str = "orchestration/work";

fn profile(id: &str, revision: u64, features: &[&str]) -> FeatureProfile {
    FeatureProfile {
        id: id.to_string(),
        revision,
        features: features
            .iter()
            .map(|feature| FeatureInstance {
                id: FeatureInstanceId::new(*feature).expect("static feature id is valid"),
                feature: FeatureId::new(*feature).expect("static feature id is valid"),
                config: serde_json::Value::Null,
            })
            .collect(),
    }
}

pub fn standard_profile() -> FeatureProfile {
    profile(
        "standard",
        2,
        &[
            WORKSPACE_READ,
            WORKSPACE_WRITE,
            PROCESS_SHELL,
            NETWORK_WEB,
            KNOWLEDGE_MEMORY,
            EXTENSION_SKILLS,
            EXTENSION_MCP,
            ORCHESTRATION_DELEGATE,
            ORCHESTRATION_WORKFLOW,
            ORCHESTRATION_WORK,
        ],
    )
}

pub fn minimal_profile() -> FeatureProfile {
    profile("minimal", 1, &[WORKSPACE_READ, WORKSPACE_WRITE])
}

pub fn research_profile() -> FeatureProfile {
    profile(
        "research",
        2,
        &[WORKSPACE_READ, NETWORK_WEB, KNOWLEDGE_MEMORY, EXTENSION_SKILLS, ORCHESTRATION_WORK],
    )
}

pub fn standard_snapshot() -> FeatureSnapshot {
    standard_profile()
        .snapshot()
        .expect("the standard feature profile is valid")
}
