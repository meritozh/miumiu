//! Feature profiles are the sole source of agent capability scope.

pub use miumiu_core::{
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

fn profile(id: &str, features: &[&str]) -> FeatureProfile {
    FeatureProfile {
        id: id.to_string(),
        revision: 1,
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
    with_work(standard_profile_v1())
}

// Frozen grants used when upgrading a configuration that predates explicit
// profiles. New template capabilities must never flow into this version.
fn standard_profile_v1() -> FeatureProfile {
    profile(
        "standard",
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
        ],
    )
}

pub fn minimal_profile() -> FeatureProfile {
    profile("minimal", &[WORKSPACE_READ, WORKSPACE_WRITE])
}

pub fn research_profile() -> FeatureProfile {
    with_work(research_profile_v1())
}

fn research_profile_v1() -> FeatureProfile {
    profile(
        "research",
        &[
            WORKSPACE_READ,
            NETWORK_WEB,
            KNOWLEDGE_MEMORY,
            EXTENSION_SKILLS,
        ],
    )
}

fn with_work(mut profile: FeatureProfile) -> FeatureProfile {
    profile.revision = 2;
    profile.features.push(FeatureInstance {
        id: FeatureInstanceId::new(ORCHESTRATION_WORK).expect("static feature id is valid"),
        feature: FeatureId::new(ORCHESTRATION_WORK).expect("static feature id is valid"),
        config: serde_json::Value::Null,
    });
    profile
}

pub(crate) fn legacy_profile(id: &str) -> Option<FeatureProfile> {
    match id {
        "standard" => Some(standard_profile_v1()),
        "research" => Some(research_profile_v1()),
        "minimal" => Some(minimal_profile()),
        _ => None,
    }
}

#[cfg(feature = "bundle-standard")]
pub fn compiled_default_profile() -> FeatureProfile {
    standard_profile()
}

#[cfg(all(not(feature = "bundle-standard"), feature = "bundle-minimal"))]
pub fn compiled_default_profile() -> FeatureProfile {
    minimal_profile()
}

#[cfg(all(
    not(feature = "bundle-standard"),
    not(feature = "bundle-minimal"),
    feature = "bundle-research"
))]
pub fn compiled_default_profile() -> FeatureProfile {
    research_profile()
}

pub fn standard_snapshot() -> FeatureSnapshot {
    standard_profile()
        .snapshot()
        .expect("the standard feature profile is valid")
}

pub fn worker_profile() -> FeatureProfile {
    profile("worker", &[WORKSPACE_READ, WORKSPACE_WRITE])
}

pub fn worker_snapshot() -> FeatureSnapshot {
    let parent = standard_snapshot();
    let child = worker_profile()
        .snapshot()
        .expect("the worker feature profile is valid");
    child
        .ensure_attenuates(&parent)
        .expect("the worker profile must attenuate the standard profile");
    child
}
