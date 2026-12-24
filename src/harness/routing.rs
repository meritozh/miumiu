//! Routing has no execution authority. Only a committed attempt may start a driver.
use super::{
    builtin::resolve_model,
    driver::{DriverInputKind, DriverTraits, Drivers, ProbeTarget, WorkspaceNeed},
    permission::{acts_unasked, resolve, Asked, Bound, Caller, Reach, Refused},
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
use miumiu_contracts::harness::{is_profile_id, MODE_REFUSED, UNKNOWN_PROFILE};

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
            is_profile_id(&profile.id) && !self.registry.drivers.reserves(&profile.id),
            "invalid custom profile id"
        );
        let components = self
            .registry
            .components
            .get()
            .context("bundle components unavailable")?;
        resolve_model(&components.model, profile.model.as_ref(), false)?;
        if let Some(names) = &profile.tools {
            let active = components
                .tools
                .snapshot(FeatureScopeId::GLOBAL, &components.features);
            ensure!(
                names.len() <= 128 && names.iter().all(|n| active.get(n).is_some()),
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
    /// What the bundle's features let a driver outside the daemon do beyond
    /// reading.
    pub reach: Reach,
    pub hard_chat_budget: bool,
    /// The widest runtime mode any attempt runs at (`maxRuntimeMode`).
    pub ceiling: RuntimeMode,
}

pub(super) struct Requirements<'a> {
    pub work_root: Option<&'a Path>,
    pub chat_workspace_root: Option<&'a Path>,
    /// Whether the call runs under a Work's lease: a Work round, or a step
    /// of its graph. It works in `work_root`, which may be none.
    pub is_work: bool,
    pub needs_work_mutation: bool,
    pub hard_model_budget: bool,
    pub external_exclusion: Option<&'a str>,
    pub recent_success: Option<&'a str>,
    /// The mode of the attempt whose agent call this is: a child call runs
    /// within it, as within `maxRuntimeMode`.
    pub parent_mode: Option<&'a EffectiveMode>,
    /// What the call's features let a driver outside the daemon do beyond
    /// reading. Under a Work's lease such a driver changes nothing (a
    /// research round only reads; a coding round runs on no such driver),
    /// so it runs in plan there.
    pub reach: Reach,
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

/// Whether routing may pick `c` though the turn did not choose it. A
/// candidate that would run a stricter mode than the turn's, such as a
/// reviewer that only plans for a turn that asked to change things, runs
/// only when the turn fixes it or its session prefers it: a session's recent
/// success, the advisor and the last-resort pick do not hand a turn to it,
/// nor disclose the owner's message to an external reviewer nobody chose.
fn runs_unchosen(c: &Candidate) -> bool {
    c.available && !c.mode.fallback
}

/// Why routing runs none of `candidates`: the reason every one was refused
/// for, when they share one (a fixed harness's own candidate, or a mode
/// above the call's bound, which refuses each alike); a fixed harness that
/// has no candidate is unknown.
fn refusal<'a>(fixed: Option<&str>, candidates: &'a [Candidate]) -> &'a str {
    match candidates.split_first() {
        None if fixed.is_some() => UNKNOWN_PROFILE,
        Some((first, rest)) if rest.iter().all(|c| c.reason == first.reason) => {
            first.reason.as_deref().unwrap_or("no_eligible_profile")
        }
        _ => "no_eligible_profile",
    }
}

/// Makes `selection` ask for no wider a mode than `mode`, the mode an earlier
/// attempt of the turn ran at: a successor runs no wider than the attempt it
/// takes over from, whatever its own default.
pub(super) fn ask_within(selection: &mut HarnessSelection, mode: &EffectiveMode) {
    selection.runtime_mode = Some(selection.runtime_mode.map_or(mode.runtime, |asked| asked.min(mode.runtime)));
    selection.interaction_mode = Some(selection.interaction_mode.map_or(mode.interaction, |asked| asked.min(mode.interaction)));
}

impl Admission<'_> {
    /// Whether a driver of `traits` can run this candidate within the scope
    /// it asks; the reason code and detail when it cannot.
    pub(super) fn admits(&self, traits: &DriverTraits) -> std::result::Result<(), (&'static str, &str)> {
        let (a, req, selection) = (self, self.requirements, self.selection);
        let plan = a.mode.interaction == InteractionMode::Plan;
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
        if pinned && (a.workspace.is_none() || selection.workspace.is_none() && !req.is_work) {
            return Err(("insufficient_isolation", "external review needs an explicit checkout"));
        }
        if !traits.meters_model_calls && req.hard_model_budget {
            return Err(("budget_unenforceable", "this adapter cannot enforce hard model limits"));
        }
        if traits.needs_shell && !req.reach.shell {
            return Err(("scope_unavailable", "this driver runs commands without asking, so the call must grant process/shell"));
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
        if plan && req.is_work && selection.workspace.is_some() && a.pinned_checkout.is_none() {
            return Err(("insufficient_isolation", "the requested checkout has no verifiable Git baseline"));
        }
        // Where nothing asks before a command, the command may act outside
        // the narrower checkout: at full access, and on an agent outside the
        // daemon at auto too.
        if acts_unasked(traits, &a.mode) && selection.workspace.is_some() && !req.is_work && a.workspace != Some(a.workspace_root) {
            return Err(("insufficient_isolation", "a narrower chat checkout requires plan or a mode that asks before commands"));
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
        // A driver outside the daemon reads a Work round's checkout in plan,
        // at the commit pinned here.
        let probe_git = selection.workspace.is_some()
            && (selection.asks_plan()
                || req.is_work && req.external_exclusion.is_none()
                || profiles.iter().any(|(id, p)| {
                    p.interaction_mode == InteractionMode::Plan && fixed.is_none_or(|f| f == id)
                }));
        let pinned_checkout = match (probe_git, workspace.as_deref()) {
            (true, Some(path)) => crate::tools::pinned_checkout::Checkout::open(path).await.ok().map(|t| t.commit),
            _ => None,
        };
        let outside = Reach { write: req.reach.write && !req.is_work, ..req.reach };
        let bound = match req.parent_mode {
            Some(parent) => Bound::ceiling(self.ceiling).under(parent),
            None => Bound::ceiling(self.ceiling),
        };
        let mut candidates = Vec::new();
        for id in self.drivers.routed().chain(profiles.keys().map(String::as_str)) {
            if fixed.is_some_and(|f| f != id) {
                continue;
            }
            let profile = profiles.get(id);
            let driver = self.drivers.for_profile(id);
            let traits = driver.traits();
            // A child call takes the chat defaults under its parent's mode,
            // a Work step as any other.
            let caller = if req.is_work && req.parent_mode.is_none() { Caller::Unattended } else { Caller::Chat };
            let asked = Asked { runtime: selection.runtime_mode, interaction: selection.interaction_mode };
            let resolved = resolve(caller, asked, bound, profile, traits, outside);
            let mode = match &resolved {
                Ok(mode) => *mode,
                Err(Refused { asked, .. }) => *asked,
            };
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
            if let Err(Refused { reason, .. }) = resolved {
                candidate.available = false;
                candidate.reason = Some(MODE_REFUSED.into());
                candidate.detail = Some(reason);
            } else if let Err((code, detail)) = admission.admits(traits) {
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
        // A fixed or preferred candidate runs even where it falls back, and
        // so does the builtin default: what a turn that chose nothing gets,
        // at `auto` as approval-required.
        let runs: fn(&Candidate) -> bool = |c| c.available;
        let chosen = [
            (fixed, "fixed", runs),
            (selection.preference.as_deref(), "user_preference", runs),
            (req.recent_success, "recent_success", runs_unchosen),
            (Some(BUILTIN), "builtin_default", runs),
        ]
        .into_iter()
        .find_map(|(id, reason, runs)| {
            id.filter(|id| candidates.iter().any(|c| runs(c) && c.profile_id == *id))
                .map(|id| (id.to_owned(), reason))
        })
        .or_else(|| {
            candidates
                .iter()
                .filter(|c| runs_unchosen(c))
                .min_by_key(|c| &c.profile_id)
                .map(|c| (c.profile_id.clone(), "eligible_profile"))
        });
        let reason = chosen
            .as_ref()
            .map(|(_, r)| *r)
            .unwrap_or_else(|| refusal(fixed, &candidates))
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
        // The advisor keeps routing's pick or names one routing could have
        // picked unchosen.
        let selected = decision.selected.as_deref();
        let eligible: Vec<&Candidate> = decision
            .candidates
            .iter()
            .filter(|c| runs_unchosen(c) || c.available && Some(c.profile_id.as_str()) == selected)
            .collect();
        if eligible.len() < 2 {
            return Ok(());
        }
        let category = if lease.is_some() {
            "background_work"
        } else if eligible.iter().all(|c| c.mode.interaction == InteractionMode::Plan) {
            "repository_review"
        } else {
            "conversation"
        };
        let offered: Vec<_> = eligible
            .iter()
            .map(|c| json!({ "id": c.profile_id, "traits": c.traits, "mode": c.mode, "cost": null, "latency": null }))
            .collect();
        let request = ChatRequest {
            task_type: TaskType::General,
            messages: vec![ChatMessage::User(json!({ "task_category": category, "eligible": offered }).to_string())],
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
        let picked = suggestion
            .filter(|s| s.reason.len() <= 512 && !s.reason.trim().is_empty())
            .and_then(|s| eligible.iter().find(|c| c.profile_id == s.candidate_id).map(|c| (s, c.profile_rev.clone())));
        let selection = picked.as_ref().map(|(s, _)| json!({ "candidate_id": s.candidate_id, "reason": s.reason }));
        if let Some((s, profile_rev)) = picked {
            decision.selected = Some(s.candidate_id);
            decision.profile_rev = Some(profile_rev);
            decision.reason = "agent_suggestion".into();
        }
        decision.advice = Some(json!({ "state": "finished", "selection": selection, "usage": usage }));
        Ok(())
    }
}
