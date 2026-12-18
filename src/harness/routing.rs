//! Routing has no execution authority. Only a committed attempt may start a driver.
use super::{drivers::ExternalDriver, AttemptCoordinator};
use crate::{
    features::{FeatureScopeId, FeatureSnapshot},
    llm::{
        router::LlmRouter,
        types::{ChatMessage, ChatRequest, ProviderId, TaskType},
    },
    runtime::execution::{ExecutionHandle, ModelCallKind},
    tools::registry::ToolRegistry,
};
use anyhow::{ensure, Context, Result};
use mmdb::{StateMutation, StateStore};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

pub use miumiu_contracts::harness::{
    Candidate, Capabilities, HarnessProfile, HarnessSelection, ModelBinding, RoutingDecision,
    BUILTIN,
};

const PROFILE_NS: &str = "runtime.harness_profiles_v1";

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
            registry.resolve_route(if work { TaskType::General } else { TaskType::Chat })?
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
    let Some(row) = state.get(PROFILE_NS, "catalog")? else {
        return Ok((Default::default(), 0));
    };
    Ok((serde_json::from_value(row.value)?, row.revision))
}

#[derive(Debug, thiserror::Error)]
#[error("harness profile changed during admission")]
pub(super) struct ProfileChanged;

pub(super) fn dispatch_guard(
    state: &StateStore,
    decision: &RoutingDecision,
) -> Result<Option<mmdb::NamespacedStateMutation>> {
    let Some(id) = decision.selected.as_deref() else {
        return Ok(None);
    };
    let Some(profile) = decision
        .candidates
        .iter()
        .find(|c| c.profile_id == id)
        .and_then(|c| c.profile.as_ref())
    else {
        return Ok(None);
    };
    let row = state.get(PROFILE_NS, "catalog")?.ok_or(ProfileChanged)?;
    if row.value.get(id) != Some(&serde_json::to_value(profile)?) {
        return Err(ProfileChanged.into());
    }
    Ok(Some(mmdb::NamespacedStateMutation::new(
        PROFILE_NS,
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

    /// Freeze the new revision only after every referenced component is verified.
    pub fn save_profile(&self, mut profile: HarnessProfile) -> Result<HarnessProfile> {
        self.validate_profile(&profile)?;
        let (mut profiles, version) = catalog(self.store.state())?;
        let revision = profiles.get(&profile.id).map_or(0, |p| p.revision);
        ensure!(revision == profile.revision, "profile revision conflict");
        ensure!(revision > 0 || profiles.len() < 64, "profile catalog is full");
        profile.revision = revision.checked_add(1).context("profile revision exhausted")?;
        profiles.insert(profile.id.clone(), profile.clone());
        self.store.state().apply(
            PROFILE_NS,
            vec![StateMutation::Put {
                key: b"catalog".to_vec(),
                value: serde_json::to_value(profiles)?,
                expected_revision: Some(version),
            }],
        )?;
        Ok(profile)
    }
}

pub(super) struct HarnessRouter {
    pub state: Arc<StateStore>,
    pub components: OnceLock<Components>,
    pub feature_digest: String,
    pub external_drivers: BTreeMap<&'static str, ExternalDriver>,
    pub state_root: PathBuf,
    pub workspace: PathBuf,
    pub read_feature: bool,
    pub hard_chat_budget: bool,
}

pub(super) struct Requirements<'a> {
    pub work_root: Option<&'a Path>,
    pub chat_workspace_root: Option<&'a Path>,
    pub is_work: bool,
    pub needs_work_mutation: bool,
    pub hard_model_budget: bool,
    pub external_exclusion: Option<&'a str>,
    pub recent_success: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suggestion {
    candidate_id: String,
    reason: String,
}

fn candidate_exclusion<'a>(
    read_feature: bool,
    workspace_root: &Path,
    selection: &HarnessSelection,
    req: &'a Requirements<'a>,
    native: bool,
    readonly: bool,
    approvals: bool,
    workspace: Option<&Path>,
    pinned_checkout: Option<&str>,
) -> Option<(&'static str, &'a str)> {
    if (selection.workspace.is_some() || readonly && !req.is_work) && workspace.is_none() {
        return Some(("workspace_unavailable", "checkout does not resolve inside the authorized root"));
    }
    if (readonly || selection.workspace.is_some()) && !read_feature {
        return Some(("insufficient_isolation", "this bundle has no workspace read grant"));
    }
    if readonly && req.needs_work_mutation {
        return Some(("scope_unavailable", "a read-only reviewer cannot provide the required coding Work mutation and evidence"));
    }
    if !native {
        if !readonly || workspace.is_none() || selection.workspace.is_none() && !req.is_work {
            return Some(("insufficient_isolation", "external review needs a read-only grant for an explicit checkout"));
        }
        if req.hard_model_budget {
            return Some(("budget_unenforceable", "this adapter cannot enforce hard model limits"));
        }
        return req.external_exclusion.map(|reason| ("scope_unavailable", reason));
    }
    if readonly && selection.workspace.is_some() && pinned_checkout.is_none() {
        return Some(("insufficient_isolation", "the requested checkout has no verifiable Git baseline"));
    }
    if !readonly && !approvals && selection.workspace.is_some() && !req.is_work && workspace != Some(workspace_root) {
        return Some(("insufficient_isolation", "a narrower chat checkout requires the read-only profile"));
    }
    None
}

impl HarnessRouter {
    pub fn driver(&self, id: &str) -> Option<ExternalDriver> {
        self.external_drivers.get(id).copied()
    }

    async fn probe_driver(
        &self,
        id: &str,
        workspace: Option<&Path>,
        work: bool,
        candidate: &mut Candidate,
    ) -> Result<()> {
        if let Some(driver) = self.driver(id) {
            let workspace = workspace.context("missing workspace grant")?;
            let probe = driver.probe(&self.state_root, workspace).await;
            candidate.version = probe.version;
            candidate.profile_rev = probe.profile_rev;
            candidate.checkout_revision = probe.checkout_rev;
            ensure!(probe.available, "{}", probe.reason.unwrap_or_else(|| "adapter unavailable".into()));
        } else if let Some(components) = self.components.get() {
            candidate.model = Some(components.model(candidate.profile.as_ref().and_then(|p| p.model.as_ref()), work)?);
        }
        Ok(())
    }

    pub async fn evaluate(&self, selection: &HarnessSelection, req: Requirements<'_>) -> RoutingDecision {
        let root = if req.is_work {
            req.work_root
        } else {
            req.chat_workspace_root.or(Some(self.workspace.as_path()))
        };
        let canonical_root = root.and_then(|r| r.canonicalize().ok());
        let workspace = selection.workspace.as_deref().or(root).and_then(|p| {
            let root = canonical_root.as_deref()?;
            let path = if p.is_absolute() { p.to_owned() } else { root.join(p) }.canonicalize().ok()?;
            (path.is_dir() && path.starts_with(root)).then_some(path)
        });
        let fixed = selection.fixed.as_deref();
        let profiles = match catalog(&self.state) {
            Ok((profiles, _)) => profiles,
            Err(error) => {
                return RoutingDecision {
                    policy_version: 1,
                    host: "local".into(),
                    advice: None,
                    selected: None,
                    reason: format!("profile catalog unavailable: {error}"),
                    candidates: vec![],
                    workspace,
                    profile_rev: None,
                };
            }
        };
        let probe_git = selection.workspace.is_some()
            && (selection.read_only
                || profiles.iter().any(|(id, p)| p.read_only && fixed.is_none_or(|f| f == id)));
        let pinned_checkout = match (probe_git, workspace.as_deref()) {
            (true, Some(path)) => crate::tools::pinned_checkout::Checkout::open(path).await.ok().map(|t| t.commit),
            _ => None,
        };
        let mut candidates = Vec::new();
        for id in std::iter::once(BUILTIN)
            .chain(self.external_drivers.keys().copied())
            .chain(profiles.keys().map(String::as_str))
        {
            if fixed.is_some_and(|f| f != id) {
                continue;
            }
            let profile = profiles.get(id);
            let native = self.driver(id).is_none();
            let readonly = selection.read_only || profile.is_some_and(|p| p.read_only);
            let approvals = selection.approve_writes || profile.is_some_and(|p| p.approve_writes);
            let mut candidate = Candidate {
                capabilities: Capabilities::default(),
                checkout_revision: None,
                model: None,
                profile: profile.cloned(),
                profile_id: id.into(),
                version: env!("CARGO_PKG_VERSION").into(),
                profile_rev: if readonly { "builtin-read-v1" } else { "builtin-v1" }.into(),
                available: true,
                reason: None,
                detail: None,
                probed_at_ms: chrono::Utc::now().timestamp_millis(),
            };
            if let Some((code, detail)) = candidate_exclusion(
                self.read_feature,
                canonical_root.as_deref().unwrap_or(&self.workspace),
                selection,
                &req,
                native,
                readonly,
                approvals,
                workspace.as_deref(),
                pinned_checkout.as_deref(),
            ) {
                candidate.available = false;
                candidate.reason = Some(code.into());
                candidate.detail = Some(detail.into());
            } else if let Err(error) = self.probe_driver(id, workspace.as_deref(), req.is_work, &mut candidate).await {
                candidate.available = false;
                candidate.reason = Some("unavailable".into());
                candidate.detail = Some(error.to_string());
            }
            if candidate.available {
                candidate.capabilities = Capabilities {
                    read_only: readonly,
                    controlled_writes: native && !readonly,
                    interrupt: true,
                    native_resume: true,
                    hard_model_budget: native,
                    pinned_git_reads: !native || readonly && pinned_checkout.is_some(),
                };
                if native {
                    candidate.checkout_revision = readonly.then(|| pinned_checkout.clone()).flatten();
                    let identity = json!([
                        self.feature_digest,
                        profile,
                        candidate.model,
                        readonly,
                        approvals,
                        workspace,
                        candidate.checkout_revision
                    ]);
                    candidate.profile_rev = blake3::hash(identity.to_string().as_bytes()).to_hex().to_string();
                }
            }
            candidates.push(candidate);
        }
        let chosen = [
            (fixed, "fixed"),
            (selection.preference.as_deref(), "user_preference"),
            (req.recent_success, "recent_success"),
            (Some(BUILTIN), "builtin_default"),
        ]
        .into_iter()
        .find_map(|(id, reason)| {
            id.filter(|id| candidates.iter().any(|c| c.available && c.profile_id == *id))
                .map(|id| (id.to_owned(), reason))
        })
        .or_else(|| {
            candidates
                .iter()
                .filter(|c| c.available)
                .min_by_key(|c| &c.profile_id)
                .map(|c| (c.profile_id.clone(), "eligible_profile"))
        });
        let reason = chosen
            .as_ref()
            .map(|(_, r)| *r)
            .unwrap_or_else(|| {
                if fixed.is_some() {
                    candidates.first().and_then(|c| c.reason.as_deref()).unwrap_or("unknown_profile")
                } else {
                    "no_eligible_profile"
                }
            })
            .to_owned();
        let selected = chosen.map(|(id, _)| id);
        let profile_rev = candidates
            .iter()
            .find(|c| Some(&c.profile_id) == selected.as_ref())
            .map(|c| c.profile_rev.clone());
        RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected,
            reason,
            workspace,
            profile_rev,
            candidates,
        }
    }

    pub(super) async fn advise(
        &self,
        run: &str,
        decision: &mut RoutingDecision,
        lease: Option<&ExecutionHandle>,
        bounded: bool,
    ) -> Result<()> {
        let Some(c) = self.components.get().filter(|c| c.advise) else {
            return Ok(());
        };
        if bounded || matches!(decision.reason.as_str(), "fixed" | "user_preference") {
            return Ok(());
        }
        let eligible: Vec<_> = decision
            .candidates
            .iter()
            .filter(|c| c.available)
            .map(|c| json!({ "id": c.profile_id, "capabilities": c.capabilities, "cost": null, "latency": null }))
            .collect();
        if eligible.len() < 2 {
            return Ok(());
        }
        let category = if lease.is_some() {
            "background_work"
        } else if decision.candidates.iter().filter(|c| c.available).all(|c| c.capabilities.read_only) {
            "repository_review"
        } else {
            "conversation"
        };
        let request = ChatRequest {
            task_type: TaskType::General,
            messages: vec![ChatMessage::User(json!({ "task_category": category, "eligible": eligible }).to_string())],
            system_prompt: Some("Choose one eligible harness. Return only a JSON object with candidate_id and a short reason.".into()),
            max_tokens: Some(128),
            temperature: Some(0.),
            tools: vec![],
            reasoning_effort: None,
        };
        let response = tokio::time::timeout(Duration::from_secs(8), async {
            if let Some(lease) = lease {
                c.model.work_chat(lease, ModelCallKind::Planner, format!("harness-advice-{run}"), request).await
            } else {
                c.model.suggest_harness(request).await
            }
        })
        .await;
        let (suggestion, usage) = match response {
            Ok(Ok(reply)) if reply.tool_calls.is_empty() => (
                reply.content.as_deref().and_then(|s| serde_json::from_str::<Suggestion>(s).ok()),
                reply.usage,
            ),
            _ => (None, None),
        };
        let valid = suggestion.filter(|s| {
            s.reason.len() <= 512
                && !s.reason.trim().is_empty()
                && decision.candidates.iter().any(|c| c.available && c.profile_id == s.candidate_id)
        });
        let selection = valid.as_ref().map(|s| json!({ "candidate_id": s.candidate_id, "reason": s.reason }));
        if let Some(candidate) = valid.as_ref().and_then(|s| {
            decision.candidates.iter().find(|c| c.available && c.profile_id == s.candidate_id)
        }) {
            decision.selected = Some(candidate.profile_id.clone());
            decision.profile_rev = Some(candidate.profile_rev.clone());
            decision.reason = "agent_suggestion".into();
        }
        decision.advice = Some(json!({ "state": "finished", "selection": selection, "usage": usage }));
        Ok(())
    }
}
