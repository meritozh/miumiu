use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_FEATURE_ID_BYTES: usize = 128;
const MAX_PROFILE_ID_BYTES: usize = 64;

/// Process-local lookup scope. This value must never be persisted; durable
/// records use a profile identity and feature digest instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FeatureScopeId(u64);

impl FeatureScopeId {
    pub const GLOBAL: Self = Self(0);

    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FeatureProfileError {
    #[error("invalid {kind} `{value}`")]
    InvalidId { kind: &'static str, value: String },
    #[error("feature profile id must be non-empty and at most {MAX_PROFILE_ID_BYTES} bytes")]
    InvalidProfileId,
    #[error("feature profile revision must be positive")]
    InvalidRevision,
    #[error("duplicate feature instance `{0}`")]
    DuplicateInstance(String),
    #[error("child profile adds or changes feature instance `{0}`")]
    Escalation(String),
    #[error("feature configuration cannot be serialized: {0}")]
    InvalidConfig(String),
}

macro_rules! feature_id {
    ($name:ident, $kind:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, FeatureProfileError> {
                let value = value.into();
                validate_id($kind, &value)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = FeatureProfileError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

feature_id!(FeatureId, "feature id");
feature_id!(FeatureInstanceId, "feature instance id");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureInstance {
    pub id: FeatureInstanceId,
    pub feature: FeatureId,
    #[serde(default)]
    pub config: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureProfile {
    pub id: String,
    pub revision: u64,
    #[serde(default)]
    pub features: Vec<FeatureInstance>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureGrant {
    pub feature: FeatureId,
    pub config_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureSnapshot {
    pub profile_id: String,
    pub profile_revision: u64,
    pub digest: String,
    pub grants: BTreeMap<FeatureInstanceId, FeatureGrant>,
}

impl FeatureProfile {
    pub fn snapshot(&self) -> Result<FeatureSnapshot, FeatureProfileError> {
        validate_profile_id(&self.id)?;
        if self.revision == 0 {
            return Err(FeatureProfileError::InvalidRevision);
        }

        let mut grants = BTreeMap::new();
        for instance in &self.features {
            if grants.contains_key(&instance.id) {
                return Err(FeatureProfileError::DuplicateInstance(
                    instance.id.to_string(),
                ));
            }
            let config = serde_json::to_vec(&instance.config)
                .map_err(|error| FeatureProfileError::InvalidConfig(error.to_string()))?;
            grants.insert(
                instance.id.clone(),
                FeatureGrant {
                    feature: instance.feature.clone(),
                    config_digest: blake3::hash(&config).to_hex().to_string(),
                },
            );
        }

        Ok(FeatureSnapshot {
            profile_id: self.id.clone(),
            profile_revision: self.revision,
            digest: hash_grants(b"miumiu.feature-profile.v1\0", &self.id, self.revision, &grants),
            grants,
        })
    }
}

impl FeatureSnapshot {
    /// Child capabilities may only remove exact parent feature instances.
    pub fn ensure_attenuates(&self, parent: &Self) -> Result<(), FeatureProfileError> {
        for (id, grant) in &self.grants {
            if parent.grants.get(id) != Some(grant) {
                return Err(FeatureProfileError::Escalation(id.to_string()));
            }
        }
        Ok(())
    }

    pub fn contains_feature_id(&self, feature: &str) -> bool {
        self.grants
            .values()
            .any(|grant| grant.feature.as_str() == feature)
    }

    pub fn contains_instance(&self, instance: &FeatureInstanceId, feature: &FeatureId) -> bool {
        self.grants
            .get(instance)
            .is_some_and(|grant| &grant.feature == feature)
    }

    pub fn attenuate(
        &self,
        profile_id: impl Into<String>,
        allowed_instances: &[&str],
    ) -> Result<Self, FeatureProfileError> {
        let profile_id = profile_id.into();
        validate_profile_id(&profile_id)?;
        let grants = self
            .grants
            .iter()
            .filter(|(id, _)| allowed_instances.contains(&id.as_str()))
            .map(|(id, grant)| (id.clone(), grant.clone()))
            .collect::<BTreeMap<_, _>>();
        let child = Self {
            profile_id: profile_id.clone(),
            profile_revision: self.profile_revision,
            digest: hash_grants(
                b"miumiu.feature-snapshot.v1\0",
                &profile_id,
                self.profile_revision,
                &grants,
            ),
            grants,
        };
        child.ensure_attenuates(self)?;
        Ok(child)
    }
}

fn hash_grants(
    domain: &[u8],
    profile_id: &str,
    revision: u64,
    grants: &BTreeMap<FeatureInstanceId, FeatureGrant>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(profile_id.as_bytes());
    hasher.update(&revision.to_be_bytes());
    for (id, grant) in grants {
        hasher.update(id.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(grant.feature.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(grant.config_digest.as_bytes());
        hasher.update(b"\0");
    }
    hasher.finalize().to_hex().to_string()
}

impl Default for FeatureSnapshot {
    fn default() -> Self {
        FeatureProfile {
            id: "default".to_string(),
            revision: 1,
            features: Vec::new(),
        }
        .snapshot()
        .expect("the built-in empty feature profile is valid")
    }
}

fn validate_profile_id(value: &str) -> Result<(), FeatureProfileError> {
    if value.is_empty() || value.len() > MAX_PROFILE_ID_BYTES || value.trim() != value {
        return Err(FeatureProfileError::InvalidProfileId);
    }
    Ok(())
}

fn validate_id(kind: &'static str, value: &str) -> Result<(), FeatureProfileError> {
    let valid = !value.is_empty()
        && value.len() <= MAX_FEATURE_ID_BYTES
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-._/".contains(&byte)
        })
        && value
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric);
    if valid {
        Ok(())
    } else {
        Err(FeatureProfileError::InvalidId {
            kind,
            value: value.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(id: &str, items: &[(&str, &str, Value)]) -> FeatureSnapshot {
        FeatureProfile {
            id: id.into(),
            revision: 1,
            features: items
                .iter()
                .map(|(inst, feat, cfg)| FeatureInstance {
                    id: FeatureInstanceId::new(*inst).unwrap(),
                    feature: FeatureId::new(*feat).unwrap(),
                    config: cfg.clone(),
                })
                .collect(),
        }
        .snapshot()
        .unwrap()
    }

    #[test]
    fn digest_is_independent_of_declaration_order() {
        let a = ("web", "network/web", json!({"limit": 8}));
        let b = ("read", "workspace/read", Value::Null);
        assert_eq!(snapshot("main", &[a.clone(), b.clone()]).digest, snapshot("main", &[b, a]).digest);
    }

    #[test]
    fn attenuation_blocks_escalation_config_changes_and_unselected_instances() {
        let parent = snapshot(
            "main",
            &[
                ("workspace-primary", "workspace/read", json!({"root": "primary"})),
                ("workspace-secret", "workspace/read", json!({"root": "secret"})),
                ("delegate", "orchestration/delegate", Value::Null),
            ],
        );
        let child = snapshot("worker", &[("workspace-primary", "workspace/read", json!({"root": "primary"}))]);
        child.ensure_attenuates(&parent).unwrap();

        let escalated = snapshot("worker", &[("shell", "process/shell", Value::Null)]);
        assert!(matches!(escalated.ensure_attenuates(&parent), Err(FeatureProfileError::Escalation(id)) if id == "shell"));

        let widened = snapshot("worker", &[("workspace-primary", "workspace/read", json!({"root": "all"}))]);
        assert!(widened.ensure_attenuates(&parent).is_err());

        let attenuated = parent.attenuate("worker", &["workspace-primary"]).unwrap();
        assert!(attenuated.grants.contains_key(&FeatureInstanceId::new("workspace-primary").unwrap()));
        assert!(!attenuated.grants.contains_key(&FeatureInstanceId::new("workspace-secret").unwrap()));
    }

    #[test]
    fn ids_are_validated_during_deserialization() {
        assert!(serde_json::from_str::<FeatureId>("\"Workspace/Read\"").is_err());
        assert!(serde_json::from_str::<FeatureId>("\"workspace/read\"").is_ok());
    }
}
