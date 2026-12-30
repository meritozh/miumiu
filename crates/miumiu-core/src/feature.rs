use std::borrow::Borrow;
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
    #[error("invalid feature id `{0}`")]
    InvalidFeatureId(String),
    #[error("feature profile id must be non-empty and at most {MAX_PROFILE_ID_BYTES} bytes")]
    InvalidProfileId,
    #[error("feature profile revision must be positive")]
    InvalidRevision,
    #[error("duplicate feature `{0}`")]
    DuplicateFeature(String),
    #[error("child profile adds or changes feature `{0}`")]
    Escalation(String),
    #[error("feature configuration cannot be serialized: {0}")]
    InvalidConfig(String),
}

/// The name of one capability, such as `workspace/read`. A profile grants a
/// feature at most once, so the name is also the grant's key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FeatureId(String);

impl FeatureId {
    pub fn new(value: impl Into<String>) -> Result<Self, FeatureProfileError> {
        let value = value.into();
        validate_feature_id(&value)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for FeatureId {
    type Error = FeatureProfileError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<FeatureId> for String {
    fn from(value: FeatureId) -> Self {
        value.0
    }
}

/// Grants are looked up by name: the id orders and compares as its string.
impl Borrow<str> for FeatureId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FeatureId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// One feature a profile grants and the configuration it is granted with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProfileFeature {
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
    pub features: Vec<ProfileFeature>,
}

/// What a snapshot holds of one granted feature: the digest of its configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureGrant {
    pub config_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureSnapshot {
    pub profile_id: String,
    pub profile_revision: u64,
    pub digest: String,
    pub grants: BTreeMap<FeatureId, FeatureGrant>,
}

impl FeatureProfile {
    pub fn snapshot(&self) -> Result<FeatureSnapshot, FeatureProfileError> {
        validate_profile_id(&self.id)?;
        if self.revision == 0 {
            return Err(FeatureProfileError::InvalidRevision);
        }

        let mut grants = BTreeMap::new();
        for entry in &self.features {
            if grants.contains_key(&entry.feature) {
                return Err(FeatureProfileError::DuplicateFeature(entry.feature.to_string()));
            }
            let config = serde_json::to_vec(&entry.config)
                .map_err(|error| FeatureProfileError::InvalidConfig(error.to_string()))?;
            grants.insert(
                entry.feature.clone(),
                FeatureGrant {
                    config_digest: blake3::hash(&config).to_hex().to_string(),
                },
            );
        }

        Ok(FeatureSnapshot {
            profile_id: self.id.clone(),
            profile_revision: self.revision,
            digest: hash_grants(b"miumiu.feature-profile.v2\0", &self.id, self.revision, &grants),
            grants,
        })
    }
}

impl FeatureSnapshot {
    /// Child capabilities may only remove parent features, each with its exact configuration.
    pub fn ensure_attenuates(&self, parent: &Self) -> Result<(), FeatureProfileError> {
        for (feature, grant) in &self.grants {
            if parent.grants.get(feature) != Some(grant) {
                return Err(FeatureProfileError::Escalation(feature.to_string()));
            }
        }
        Ok(())
    }

    pub fn contains_feature_id(&self, feature: &str) -> bool {
        self.grants.contains_key(feature)
    }

    pub fn without(
        &self,
        profile_id: impl Into<String>,
        feature: &str,
    ) -> Result<Self, FeatureProfileError> {
        let retained: Vec<_> = self.grants.keys().map(FeatureId::as_str)
            .filter(|id| *id != feature)
            .collect();
        self.attenuate(profile_id, &retained)
    }

    pub fn attenuate(
        &self,
        profile_id: impl Into<String>,
        allowed_features: &[&str],
    ) -> Result<Self, FeatureProfileError> {
        let profile_id = profile_id.into();
        validate_profile_id(&profile_id)?;
        let grants = self
            .grants
            .iter()
            .filter(|(feature, _)| allowed_features.contains(&feature.as_str()))
            .map(|(feature, grant)| (feature.clone(), grant.clone()))
            .collect::<BTreeMap<_, _>>();
        let child = Self {
            profile_id: profile_id.clone(),
            profile_revision: self.profile_revision,
            digest: hash_grants(
                b"miumiu.feature-snapshot.v2\0",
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
    grants: &BTreeMap<FeatureId, FeatureGrant>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(profile_id.as_bytes());
    hasher.update(&revision.to_be_bytes());
    for (feature, grant) in grants {
        hasher.update(feature.as_str().as_bytes());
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

fn validate_feature_id(value: &str) -> Result<(), FeatureProfileError> {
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
        Err(FeatureProfileError::InvalidFeatureId(value.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile(id: &str, items: &[(&str, Value)]) -> FeatureProfile {
        FeatureProfile {
            id: id.into(),
            revision: 1,
            features: items
                .iter()
                .map(|(feature, config)| ProfileFeature {
                    feature: FeatureId::new(*feature).unwrap(),
                    config: config.clone(),
                })
                .collect(),
        }
    }

    fn snapshot(id: &str, items: &[(&str, Value)]) -> FeatureSnapshot {
        profile(id, items).snapshot().unwrap()
    }

    #[test]
    fn digest_is_independent_of_declaration_order() {
        let a = ("network/web", json!({"limit": 8}));
        let b = ("workspace/read", Value::Null);
        assert_eq!(snapshot("main", &[a.clone(), b.clone()]).digest, snapshot("main", &[b, a]).digest);
    }

    #[test]
    fn a_profile_grants_each_feature_once() {
        let twice = profile(
            "main",
            &[("workspace/read", json!({"root": "primary"})), ("workspace/read", json!({"root": "secret"}))],
        );
        assert_eq!(twice.snapshot(), Err(FeatureProfileError::DuplicateFeature("workspace/read".into())));
    }

    #[test]
    fn attenuation_blocks_escalation_config_changes_and_unselected_features() {
        let parent = snapshot(
            "main",
            &[
                ("workspace/read", json!({"root": "primary"})),
                ("network/web", Value::Null),
                ("orchestration/delegate", Value::Null),
            ],
        );
        let child = snapshot("worker", &[("workspace/read", json!({"root": "primary"}))]);
        child.ensure_attenuates(&parent).unwrap();

        let escalated = snapshot("worker", &[("process/shell", Value::Null)]);
        assert_eq!(escalated.ensure_attenuates(&parent), Err(FeatureProfileError::Escalation("process/shell".into())));

        let widened = snapshot("worker", &[("workspace/read", json!({"root": "all"}))]);
        assert!(widened.ensure_attenuates(&parent).is_err());

        let attenuated = parent.attenuate("worker", &["workspace/read"]).unwrap();
        assert!(attenuated.contains_feature_id("workspace/read"));
        assert!(!attenuated.contains_feature_id("network/web"));
        assert_eq!(attenuated.grants["workspace/read"], parent.grants["workspace/read"]);
    }

    #[test]
    fn without_removes_exactly_one_grant() {
        let parent = snapshot("main", &[
            ("workspace/read", json!({"root": "primary"})),
            ("network/web", Value::Null),
            ("orchestration/delegate", Value::Null),
        ]);
        let child = parent.without("child", "orchestration/delegate").unwrap();
        assert_eq!(child, parent.attenuate("child", &["workspace/read", "network/web"]).unwrap());
        child.ensure_attenuates(&parent).unwrap();
    }

    #[test]
    fn snapshots_persist_grants_keyed_by_feature() {
        let snapshot = snapshot("main", &[("workspace/read", Value::Null)]);
        let null_digest = blake3::hash(b"null").to_hex().to_string();
        assert_eq!(
            serde_json::to_value(&snapshot).unwrap(),
            json!({
                "profileId": "main",
                "profileRevision": 1,
                "digest": snapshot.digest,
                "grants": { "workspace/read": { "configDigest": null_digest } },
            })
        );
    }

    #[test]
    fn ids_are_validated_during_deserialization() {
        assert!(serde_json::from_str::<FeatureId>("\"Workspace/Read\"").is_err());
        assert!(serde_json::from_str::<FeatureId>("\"workspace/read\"").is_ok());
        // A profile entry is a feature and its configuration; instance ids are gone.
        let entry = json!({"id": "workspace/read", "feature": "workspace/read"});
        assert!(serde_json::from_value::<ProfileFeature>(entry).is_err());
    }
}
