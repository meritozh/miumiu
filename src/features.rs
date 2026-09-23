//! Feature profiles are the sole source of agent capability scope.
//!
//! The profile constants and concrete bundle profiles were moved to
//! miumiu-contracts (Phase 2). Re-exported here so existing
//! `crate::features::*` paths keep working.

pub use miumiu_contracts::features::{
    compiled_default_profile, minimal_profile, research_profile, standard_profile,
    standard_snapshot, worker_profile, worker_snapshot, EXTENSION_MCP, EXTENSION_SKILLS,
    KNOWLEDGE_MEMORY, NETWORK_WEB, ORCHESTRATION_DELEGATE, ORCHESTRATION_WORKFLOW, PROCESS_SHELL,
    WORKSPACE_READ, WORKSPACE_WRITE,
};

pub use miumiu_core::{
    FeatureId, FeatureInstance, FeatureInstanceId, FeatureProfile, FeatureProfileError,
    FeatureScopeId, FeatureSnapshot,
};
