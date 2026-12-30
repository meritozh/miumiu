//! Feature profiles are the sole source of agent capability scope.

use serde::{Deserialize, Serialize};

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

/// A session can opt out of its profile's memory grant, never add one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionMemory {
    #[default]
    Profile,
    Off,
}

impl SessionMemory {
    pub fn features(self, profile: &FeatureSnapshot) -> Result<FeatureSnapshot, FeatureProfileError> {
        match self {
            Self::Off if profile.contains_feature_id(KNOWLEDGE_MEMORY) => {
                profile.without(profile.profile_id.clone(), KNOWLEDGE_MEMORY)
            }
            _ => Ok(profile.clone()),
        }
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_is_identity() {
        let profile = standard_snapshot();
        assert_eq!(SessionMemory::default().features(&profile).unwrap(), profile);
    }

    #[test]
    fn off_only_subtracts_memory() {
        let profile = standard_snapshot();
        let off = SessionMemory::Off.features(&profile).unwrap();
        off.ensure_attenuates(&profile).unwrap();
        assert_eq!(off.profile_id, profile.profile_id);
        assert_eq!(off.profile_revision, profile.profile_revision);
        assert_ne!(off.digest, profile.digest);
        assert!(!off.contains_feature_id(KNOWLEDGE_MEMORY));
        assert_eq!(off.grants.len() + 1, profile.grants.len());
    }

    #[test]
    fn both_choices_preserve_a_profile_without_memory() {
        let mut reader = standard_profile();
        reader.features.retain(|entry| entry.feature.as_str() == WORKSPACE_READ);
        let profile = reader.snapshot().unwrap();
        for choice in [SessionMemory::Off, SessionMemory::Profile] {
            let features = choice.features(&profile).unwrap();
            features.ensure_attenuates(&profile).unwrap();
            assert_eq!(features, profile);
        }
    }
}
