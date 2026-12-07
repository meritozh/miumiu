//! Host-validated, versioned configurations for the in-process harness.
//! A definition can narrow the existing tool grant and bind an installed model.
use super::{routing::BUILTIN, AttemptCoordinator};
use crate::{
    features::{FeatureScopeId, FeatureSnapshot},
    llm::{
        router::LlmRouter,
        types::{ProviderId, TaskType},
    },
    tools::registry::ToolRegistry,
};
use anyhow::{ensure, Context, Result};
use mmdb::{StateMutation, StateStore};
use std::{collections::BTreeMap, sync::Arc};

const NS: &str = "runtime.harness_profiles_v1";

pub use miumiu_contracts::harness::{HarnessProfile, ModelBinding};
pub(super) struct Components {
    pub model: Arc<LlmRouter>,
    pub tools: Arc<ToolRegistry>,
    pub features: FeatureSnapshot,
    pub advise: bool,
}

impl Components {
    pub fn model(&self, binding: Option<&ModelBinding>, work: bool) -> Result<ModelBinding> {
        let registry = self.model.registry();
        let route = if let Some(binding) = binding {
            let id = ProviderId::from_route_name(&binding.provider)
                .context("unknown profile provider")?;
            registry.resolve_provider_model(id, &binding.model)?
        } else {
            registry.resolve_route(if work {
                TaskType::General
            } else {
                TaskType::Chat
            })?
        };
        ensure!(
            self.model.has_provider(route.provider.id) && route.provider.is_authenticated(),
            "model adapter or credentials unavailable"
        );
        Ok(ModelBinding {
            provider: route.route.provider,
            model: route.route.model,
        })
    }
}

pub(super) fn catalog(state: &StateStore) -> Result<(BTreeMap<String, HarnessProfile>, u64)> {
    let Some(row) = state.get(NS, "catalog")? else {
        return Ok((Default::default(), 0));
    };
    Ok((serde_json::from_value(row.value)?, row.revision))
}

#[derive(Debug, thiserror::Error)]
#[error("harness profile changed during admission")]
pub(super) struct ProfileChanged;

pub(super) fn dispatch_guard(
    state: &StateStore,
    decision: &serde_json::Value,
) -> Result<Option<mmdb::NamespacedStateMutation>> {
    let id = decision["selected"].as_str();
    let chosen = decision["candidates"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["profile_id"].as_str() == id));
    let Some(profile) = chosen
        .and_then(|c| c.get("profile"))
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    let row = state.get(NS, "catalog")?.ok_or(ProfileChanged)?;
    if row.value.get(id.unwrap_or_default()) != Some(profile) {
        return Err(ProfileChanged.into());
    }
    Ok(Some(mmdb::NamespacedStateMutation::new(
        NS,
        StateMutation::Put {
            key: b"catalog".to_vec(),
            value: row.value,
            expected_revision: Some(row.revision),
        },
    )))
}

impl AttemptCoordinator {
    fn validate_profile(&self, profile: &HarnessProfile) -> Result<()> {
        ensure!(
            !profile.id.is_empty()
                && profile.id.len() <= 64
                && profile
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && ![BUILTIN, "codex", "claude-code"].contains(&profile.id.as_str()),
            "invalid custom profile id"
        );
        let components = self
            .registry
            .components
            .get()
            .context("bundle components unavailable")?;
        components.model(profile.model.as_ref(), false)?;
        if let Some(names) = &profile.tools {
            let active = components
                .tools
                .snapshot(FeatureScopeId::GLOBAL, &components.features);
            ensure!(
                names.len() <= 128
                    && names.iter().all(|n| active.get(n).is_some()
                        || profile.read_only
                            && self.registry.read_feature
                            && matches!(n.as_str(), "list_files" | "read_file")),
                "profile references a tool outside the installed grant"
            );
        }
        Ok(())
    }

    pub fn profiles(&self) -> Result<Vec<HarnessProfile>> {
        Ok(catalog(self.store.state())?.0.into_values().collect())
    }
    /// The submitted revision is the client's expected revision (zero for create).
    /// Freeze the new revision only after every referenced component is verified.
    pub fn save_profile(&self, mut profile: HarnessProfile) -> Result<HarnessProfile> {
        self.validate_profile(&profile)?;
        let (mut profiles, version) = catalog(self.store.state())?;
        let revision = profiles.get(&profile.id).map_or(0, |p| p.revision);
        ensure!(revision == profile.revision, "profile revision conflict");
        ensure!(
            revision > 0 || profiles.len() < 64,
            "profile catalog is full"
        );
        profile.revision = revision
            .checked_add(1)
            .context("profile revision exhausted")?;
        profiles.insert(profile.id.clone(), profile.clone());
        self.store.state().apply(
            NS,
            vec![StateMutation::Put {
                key: b"catalog".to_vec(),
                value: serde_json::to_value(profiles)?,
                expected_revision: Some(version),
            }],
        )?;
        Ok(profile)
    }
}
