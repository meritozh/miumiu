//! Host-validated, versioned configurations for the in-process harness.
//! A definition can narrow the existing tool grant and bind an installed model.
use super::{routing::BUILTIN, AttemptCoordinator};
use crate::{
    features::{FeatureScopeId, FeatureSnapshot},
    llm::{
        router::LlmRouter,
        types::{ProviderId, RouteConfig, TaskType},
    },
    tools::registry::ToolRegistry,
};
use anyhow::{ensure, Context, Result};
use mmdb::{StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const NS: &str = "runtime.harness_profiles_v1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelBinding {
    pub provider: String,
    pub model: String,
}

impl ModelBinding {
    pub(crate) fn route(&self) -> RouteConfig {
        RouteConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            fallback: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessProfile {
    pub id: String,
    pub revision: u64,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub approve_writes: bool,
    #[serde(default)]
    pub model: Option<ModelBinding>,
    /// None inherits the current authorized tools. An explicit empty set grants none.
    #[serde(default)]
    pub tools: Option<BTreeSet<String>>,
    #[serde(default)]
    pub model_call_limit: Option<std::num::NonZeroUsize>,
    #[serde(default)]
    pub token_limit: Option<std::num::NonZeroU64>,
}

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

struct Propose(std::sync::Weak<AttemptCoordinator>);

#[async_trait::async_trait]
impl crate::tools::types::ToolHandler for Propose {
    fn requires_user_turn(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &crate::tools::types::ToolInvocationContext,
    ) -> Result<serde_json::Value> {
        let user = ctx.user_turn.as_ref().context("live user turn required")?;
        user.validate(ctx.feature_scope, ctx.run.as_ref()).await?;
        let host = self.0.upgrade().context("harness service unavailable")?;
        let mut proposal: HarnessProfile = serde_json::from_value(input.clone())?;
        let (profiles, _) = catalog(host.store.state())?;
        proposal.revision = profiles.get(&proposal.id).map_or(0, |p| p.revision);
        host.validate_profile(&proposal)?;
        Ok(serde_json::json!({"state":"proposed","profile":proposal}))
    }
}

impl AttemptCoordinator {
    pub(crate) fn proposal_tool(self: &Arc<Self>) -> crate::tools::types::Tool {
        crate::tools::types::Tool{name:"propose_harness_profile".into(),
            description:"Propose a reusable builtin harness configuration for the user to inspect and save. The host validates installed tools and model. A proposal grants no authority.".into(),
            input_schema:serde_json::json!({"type":"object","required":["id","revision"],"additionalProperties":false,"properties":{
                "id":{"type":"string","maxLength":64},"revision":{"type":"integer","minimum":0},
                "read_only":{"type":"boolean"},"approve_writes":{"type":"boolean"},
                "model":{"type":"object","required":["provider","model"],"properties":{"provider":{"type":"string"},"model":{"type":"string"}}},
                "tools":{"type":"array","maxItems":128,"items":{"type":"string"}},"model_call_limit":{"type":"integer","minimum":1},"token_limit":{"type":"integer","minimum":1}
            }}),output_schema:serde_json::json!({"type":"object","required":["state","profile"]}),
            feature:crate::features::FeatureId::new(crate::features::ORCHESTRATION_DELEGATE).expect("static feature"),
            effect:miumiu_contracts::tool::ToolEffectContract::read_only(),memory_exposure:miumiu_contracts::tool::MemoryExposureContract::none(),handler:Arc::new(Propose(Arc::downgrade(self)))}
    }
}
