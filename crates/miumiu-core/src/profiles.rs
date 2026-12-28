//! Feature profiles are the sole source of agent capability scope.

pub use crate::{
    FeatureId, FeatureProfile, FeatureProfileError, FeatureScopeId, FeatureSnapshot,
    ProfileFeature,
};

pub const WORKSPACE_READ: &str = "workspace/read";
pub const WORKSPACE_WRITE: &str = "workspace/write";
pub const PROCESS_SHELL: &str = "process/shell";
pub const NETWORK_WEB: &str = "network/web";
pub const KNOWLEDGE_ONTOLOGY: &str = "knowledge/ontology";
pub const KNOWLEDGE_MEMORY: &str = "knowledge/memory";
pub const EXTENSION_SKILLS: &str = "extension/skills";
pub const EXTENSION_MCP: &str = "extension/mcp";
pub const ORCHESTRATION_DELEGATE: &str = "orchestration/delegate";

pub const KNOWN_FEATURES: &[&str] = &[
    WORKSPACE_READ,
    WORKSPACE_WRITE,
    PROCESS_SHELL,
    NETWORK_WEB,
    KNOWLEDGE_MEMORY,
    KNOWLEDGE_ONTOLOGY,
    EXTENSION_SKILLS,
    EXTENSION_MCP,
    ORCHESTRATION_DELEGATE,
];

pub fn standard_profile() -> FeatureProfile {
    FeatureProfile {
        id: "standard".into(),
        revision: 4,
        features: KNOWN_FEATURES
            .iter()
            .map(|feature| ProfileFeature {
                feature: FeatureId::new(*feature).expect("static feature id is valid"),
                config: serde_json::Value::Null,
            })
            .collect(),
    }
}

pub fn standard_snapshot() -> FeatureSnapshot {
    standard_profile()
        .snapshot()
        .expect("the standard feature profile is valid")
}
