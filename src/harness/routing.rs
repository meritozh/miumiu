//! Routing has no execution authority. Only a committed attempt may start a driver.
use super::{
    drivers::ExternalDriver,
    profiles::{self, Components},
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub use miumiu_contracts::harness::{
    Candidate, Capabilities, HarnessSelection, RoutingDecision, BUILTIN,
};
pub(super) struct HarnessRouter {
    pub state: Arc<mmdb::StateStore>,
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
    pub is_work: bool,
    pub needs_work_mutation: bool,
    pub hard_model_budget: bool,
    pub external_exclusion: Option<&'a str>,
    pub recent_success: Option<&'a str>,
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
        return Some((
            "workspace_unavailable",
            "checkout does not resolve inside the authorized root",
        ));
    }
    if (readonly || selection.workspace.is_some()) && !read_feature {
        return Some((
            "insufficient_isolation",
            "this bundle has no workspace read grant",
        ));
    }
    if readonly && req.needs_work_mutation {
        return Some((
            "scope_unavailable",
            "a read-only reviewer cannot provide the required coding Work mutation and evidence",
        ));
    }
    if !native {
        if !readonly || workspace.is_none() || selection.workspace.is_none() && !req.is_work {
            return Some((
                "insufficient_isolation",
                "external review needs a read-only grant for an explicit checkout",
            ));
        }
        if req.hard_model_budget {
            return Some((
                "budget_unenforceable",
                "this adapter cannot enforce hard model limits",
            ));
        }
        return req.external_exclusion.map(|reason| ("scope_unavailable", reason));
    }
    if readonly && selection.workspace.is_some() && pinned_checkout.is_none() {
        return Some((
            "insufficient_isolation",
            "the requested checkout has no verifiable Git baseline",
        ));
    }
    if !readonly
        && !approvals
        && selection.workspace.is_some()
        && !req.is_work
        && workspace != Some(workspace_root)
    {
        return Some((
            "insufficient_isolation",
            "a narrower chat checkout requires the read-only profile",
        ));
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
    ) -> anyhow::Result<()> {
        if let Some(driver) = self.driver(id) {
            let workspace =
                workspace.ok_or_else(|| anyhow::anyhow!("missing workspace grant"))?;
            let probe = driver.probe(&self.state_root, workspace).await;
            candidate.version = probe.version;
            candidate.profile_rev = probe.profile_rev;
            candidate.checkout_revision = probe.checkout_rev;
            anyhow::ensure!(
                probe.available,
                "{}",
                probe.reason.unwrap_or_else(|| "adapter unavailable".into())
            );
        } else if let Some(components) = self.components.get() {
            candidate.model = Some(components.model(
                candidate.profile.as_ref().and_then(|p| p.model.as_ref()),
                work,
            )?);
        }
        Ok(())
    }

    pub async fn evaluate(
        &self,
        selection: &HarnessSelection,
        req: Requirements<'_>,
    ) -> RoutingDecision {
        let root = if req.is_work {
            req.work_root
        } else {
            Some(self.workspace.as_path())
        };
        let requested = selection.workspace.as_deref().or(root);
        let workspace = requested.and_then(|p| {
            let root = root?.canonicalize().ok()?;
            let path = if p.is_absolute() {
                p.to_owned()
            } else {
                root.join(p)
            };
            let path = path.canonicalize().ok()?;
            (path.is_dir() && path.starts_with(root)).then_some(path)
        });
        let mut candidates = Vec::new();
        let fixed = selection.fixed.as_deref();
        let readonly = selection.read_only;
        let profiles = match profiles::catalog(&self.state) {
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
                }
            }
        };
        let probe_git = selection.workspace.is_some()
            && (readonly
                || profiles
                    .iter()
                    .any(|(id, p)| p.read_only && fixed.is_none_or(|f| f == id)));
        let pinned_checkout = if probe_git {
            if let Some(path) = workspace.as_deref() {
                super::drivers::checkout::Checkout::open(path)
                    .await
                    .ok()
                    .map(|tree| tree.commit)
            } else {
                None
            }
        } else {
            None
        };
        for id in std::iter::once(BUILTIN)
            .chain(self.external_drivers.keys().copied())
            .chain(profiles.keys().map(String::as_str))
        {
            if fixed.is_some_and(|f| f != id) {
                continue;
            }
            let profile = profiles.get(id);
            let native = self.driver(id).is_none();
            let readonly = readonly || profile.is_some_and(|p| p.read_only);
            let approvals = selection.approve_writes || profile.is_some_and(|p| p.approve_writes);
            let mut candidate = Candidate {
                capabilities: Capabilities::default(),
                checkout_revision: None,
                model: None,
                profile: profile.cloned(),
                profile_id: id.into(),
                version: env!("CARGO_PKG_VERSION").into(),
                profile_rev: if readonly {
                    "builtin-read-v1"
                } else {
                    "builtin-v1"
                }
                .into(),
                available: true,
                reason: None,
                detail: None,
                probed_at_ms: chrono::Utc::now().timestamp_millis(),
            };
            let exclusion = candidate_exclusion(
                self.read_feature,
                &self.workspace,
                selection,
                &req,
                native,
                readonly,
                approvals,
                workspace.as_deref(),
                pinned_checkout.as_deref(),
            );
            if let Some((code, detail)) = exclusion {
                candidate.available = false;
                candidate.reason = Some(code.into());
                candidate.detail = Some(detail.into());
            } else if let Err(error) = self
                .probe_driver(id, workspace.as_deref(), req.is_work, &mut candidate)
                .await
            {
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
                    candidate.checkout_revision =
                        readonly.then(|| pinned_checkout.clone()).flatten();
                    let identity = serde_json::json!([
                        self.feature_digest,
                        profile,
                        candidate.model,
                        readonly,
                        approvals,
                        workspace,
                        candidate.checkout_revision
                    ]);
                    candidate.profile_rev = blake3::hash(identity.to_string().as_bytes())
                        .to_hex()
                        .to_string();
                }
            }
            candidates.push(candidate);
        }
        let eligible = |id: &str| candidates.iter().any(|c| c.available && c.profile_id == id);
        let chosen = [
            (fixed, "fixed"),
            (selection.preference.as_deref(), "user_preference"),
            (req.recent_success, "recent_success"),
            (Some(BUILTIN), "builtin_default"),
        ]
        .into_iter()
        .find_map(|(id, reason)| {
            id.filter(|id| eligible(id))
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
                    candidates
                        .first()
                        .and_then(|c| c.reason.as_deref())
                        .unwrap_or("unknown_profile")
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
}
