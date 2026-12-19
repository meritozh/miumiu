//! Routing has no execution authority. Only a committed attempt may start a driver.
use super::{
    builtin::resolve_model,
    driver::{DriverInputKind, DriverModes, DriverTraits, Drivers, ProbeTarget, WorkspaceNeed},
    AttemptCoordinator,
};
use crate::{
    features::{FeatureScopeId, FeatureSnapshot},
    llm::{
        router::LlmRouter,
        types::{ChatMessage, ChatRequest, TaskType},
    },
    runtime::execution::{ExecutionHandle, ModelCallKind},
    tools::registry::ToolRegistry,
};
use anyhow::{ensure, Context, Result};
use miumiu_contracts::permission::{EffectiveMode, InteractionMode, RuntimeMode};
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
    Candidate, HarnessProfile, HarnessSelection, ModelBinding, RoutingDecision, BUILTIN,
};

const PROFILE_NS: &str = "runtime.harness_profiles_v1";

pub(super) struct Components {
    pub model: Arc<LlmRouter>,
    pub tools: Arc<ToolRegistry>,
    pub features: FeatureSnapshot,
    pub advise: bool,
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
                && !self.registry.drivers.reserves(&profile.id),
            "invalid custom profile id"
        );
        let components = self
            .registry
            .components
            .get()
            .context("bundle components unavailable")?;
        resolve_model(&components.model, profile.model.as_ref(), false)?;
        if let Some(ceiling) = profile.runtime_mode {
            ensure!(
                runs(self.registry.drivers.for_profile(&profile.id).traits(), ceiling),
                "runtime mode {} is not supported yet",
                serde_json::to_value(ceiling)?
            );
        }
        if let Some(names) = &profile.tools {
            let active = components
                .tools
                .snapshot(FeatureScopeId::GLOBAL, &components.features);
            ensure!(
                names.len() <= 128
                    && names.iter().all(|n| active.get(n).is_some()
                        || profile.interaction_mode == InteractionMode::Plan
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
    pub drivers: Drivers,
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

/// One candidate as routing resolved it, for its driver to admit or exclude.
pub(super) struct Admission<'a> {
    pub requirements: &'a Requirements<'a>,
    pub selection: &'a HarnessSelection,
    /// Whether the bundle grants workspace reads at all.
    pub read_feature: bool,
    /// The root the turn's workspace must resolve inside.
    pub workspace_root: &'a Path,
    pub workspace: Option<&'a Path>,
    pub pinned_checkout: Option<&'a str>,
    /// The mode the candidate's attempt would run at.
    pub mode: EffectiveMode,
}

/// The mode a turn on `selection` runs at under the ceilings of `profile`. A
/// selection that names no mode runs at full access, free to change things.
pub(super) fn requested_mode(selection: &HarnessSelection, profile: Option<&HarnessProfile>) -> EffectiveMode {
    let mut mode = EffectiveMode { requested: selection.runtime_mode, ..Default::default() };
    mode.runtime = selection.runtime_mode.unwrap_or(mode.runtime);
    mode.interaction = selection.interaction_mode.unwrap_or(mode.interaction);
    if let Some(profile) = profile {
        mode.runtime = mode.runtime.min(profile.runtime_mode.unwrap_or(RuntimeMode::FullAccess));
        mode.interaction = mode.interaction.min(profile.interaction_mode);
    }
    mode
}

/// Narrows `selection` to ask for no wider a mode than `mode`, the mode an
/// earlier attempt of the turn ran at.
pub(super) fn ask_within(selection: &mut HarnessSelection, mode: &EffectiveMode) {
    let asked = requested_mode(selection, None);
    if mode.runtime < asked.runtime {
        selection.runtime_mode = Some(mode.runtime);
    }
    if mode.interaction < asked.interaction {
        selection.interaction_mode = Some(mode.interaction);
    }
}

/// Whether a driver of `traits` runs an attempt at `runtime` as asked. One
/// that only plans runs every attempt in plan, where the runtime mode
/// changes nothing; any other declares the runtime modes it runs, and runs
/// no other rather than running one as another.
fn runs(traits: &DriverTraits, runtime: RuntimeMode) -> bool {
    match traits.modes {
        DriverModes::PlanOnly => true,
        DriverModes::Runtime(modes) => modes.contains(runtime),
    }
}

impl Admission<'_> {
    /// Whether a driver of `traits` can run this candidate within the scope
    /// it asks; the reason code and detail when it cannot.
    pub(super) fn admits(&self, traits: &DriverTraits) -> std::result::Result<(), (&'static str, &str)> {
        let (a, req, selection) = (self, self.requirements, self.selection);
        let plan = a.mode.interaction == InteractionMode::Plan;
        let asks_writes = a.mode.runtime == RuntimeMode::ApprovalRequired;
        if (selection.workspace.is_some() || plan && !req.is_work) && a.workspace.is_none() {
            return Err(("workspace_unavailable", "checkout does not resolve inside the authorized root"));
        }
        if (plan || selection.workspace.is_some()) && !a.read_feature {
            return Err(("insufficient_isolation", "this bundle has no workspace read grant"));
        }
        if plan && req.needs_work_mutation {
            return Err(("scope_unavailable", "a read-only reviewer cannot provide the required coding Work mutation and evidence"));
        }
        let pinned = traits.workspace == WorkspaceNeed::PinnedCheckout;
        if pinned && (!plan || a.workspace.is_none() || selection.workspace.is_none() && !req.is_work) {
            return Err(("insufficient_isolation", "external review needs a read-only grant for an explicit checkout"));
        }
        if traits.modes == DriverModes::PlanOnly && !plan {
            return Err(("insufficient_isolation", "this driver runs only in plan"));
        }
        if !runs(traits, a.mode.runtime) {
            return Err(("mode_unsupported", "this driver does not run this runtime mode yet"));
        }
        if !traits.meters_model_calls && req.hard_model_budget {
            return Err(("budget_unenforceable", "this adapter cannot enforce hard model limits"));
        }
        if traits.input == DriverInputKind::DisclosedText {
            if let Some(reason) = req.external_exclusion {
                return Err(("scope_unavailable", reason));
            }
        }
        // A driver that pins the checkout itself opens it in its probe; the
        // rules below govern the host's own review and write jail.
        if pinned {
            return Ok(());
        }
        if plan && selection.workspace.is_some() && a.pinned_checkout.is_none() {
            return Err(("insufficient_isolation", "the requested checkout has no verifiable Git baseline"));
        }
        if !plan && !asks_writes && selection.workspace.is_some() && !req.is_work && a.workspace != Some(a.workspace_root) {
            return Err(("insufficient_isolation", "a narrower chat checkout requires the read-only profile"));
        }
        Ok(())
    }
}

impl HarnessRouter {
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
            && (selection.asks_plan()
                || profiles.iter().any(|(id, p)| {
                    p.interaction_mode == InteractionMode::Plan && fixed.is_none_or(|f| f == id)
                }));
        let pinned_checkout = match (probe_git, workspace.as_deref()) {
            (true, Some(path)) => crate::tools::pinned_checkout::Checkout::open(path).await.ok().map(|t| t.commit),
            _ => None,
        };
        let mut candidates = Vec::new();
        for id in self.drivers.routed().chain(profiles.keys().map(String::as_str)) {
            if fixed.is_some_and(|f| f != id) {
                continue;
            }
            let profile = profiles.get(id);
            let driver = self.drivers.for_profile(id);
            let traits = driver.traits();
            let mode = requested_mode(selection, profile);
            let mut candidate = Candidate {
                driver: driver.id().into(),
                traits: *traits,
                mode,
                checkout_revision: None,
                model: None,
                profile: profile.cloned(),
                profile_id: id.into(),
                version: env!("CARGO_PKG_VERSION").into(),
                profile_rev: super::builtin::unprobed_revision(mode.interaction == InteractionMode::Plan).into(),
                available: true,
                reason: None,
                detail: None,
                probed_at_ms: chrono::Utc::now().timestamp_millis(),
            };
            let admission = Admission {
                requirements: &req,
                selection,
                read_feature: self.read_feature,
                workspace_root: canonical_root.as_deref().unwrap_or(&self.workspace),
                workspace: workspace.as_deref(),
                pinned_checkout: pinned_checkout.as_deref(),
                mode,
            };
            if let Err((code, detail)) = admission.admits(traits) {
                candidate.available = false;
                candidate.reason = Some(code.into());
                candidate.detail = Some(detail.into());
            } else {
                let probe = driver
                    .probe(&ProbeTarget {
                        profile,
                        workspace: workspace.as_deref(),
                        is_work: req.is_work,
                        mode,
                        pinned_checkout: pinned_checkout.as_deref(),
                    })
                    .await;
                candidate.version = probe.version;
                candidate.profile_rev = probe.profile_rev;
                candidate.checkout_revision = probe.checkout_rev;
                candidate.model = probe.model;
                if !probe.available {
                    candidate.available = false;
                    candidate.reason = Some("unavailable".into());
                    candidate.detail = Some(probe.reason.unwrap_or_else(|| "adapter unavailable".into()));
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
            .map(|c| json!({ "id": c.profile_id, "traits": c.traits, "mode": c.mode, "cost": null, "latency": null }))
            .collect();
        if eligible.len() < 2 {
            return Ok(());
        }
        let category = if lease.is_some() {
            "background_work"
        } else if decision.candidates.iter().filter(|c| c.available).all(|c| c.mode.interaction == InteractionMode::Plan) {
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
