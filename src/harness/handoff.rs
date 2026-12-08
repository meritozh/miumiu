//! A successor inherits the host's effective grant and the spent portion of
//! every preceding fence. Target selection can only narrow that authority.
use super::{
    disclosure::Package,
    ledger::{usage_tokens, AttemptKey, AttemptLedger, AttemptPhase, AttemptRecord, ControlCommand},
    routing::Requirements,
    AttemptCoordinator, Candidate, HarnessSelection, RoutingDecision, TurnRequest,
};
use crate::{
    agent::types::AgentRunBudget,
    work::{WorkBudget, WorkUsage},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
    time::Duration,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Spend {
    calls: Option<u64>,
    tokens: Option<u64>,
}

impl Spend {
    fn zero() -> Self {
        Self {
            calls: Some(0),
            tokens: Some(0),
        }
    }

    fn add(&mut self, calls: Option<u64>, tokens: Option<u64>) {
        self.calls = self.calls.zip(calls).and_then(|(a, b)| a.checked_add(b));
        self.tokens = self.tokens.zip(tokens).and_then(|(a, b)| a.checked_add(b));
    }
}

fn minimum<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct EffectiveGrant {
    pub read_only: bool,
    pub approve_writes: bool,
    pub tools: Option<BTreeSet<String>>,
    calls: Option<u64>,
    tokens: Option<u64>,
    deadline_ms: Option<i64>,
    prior: Spend,
    explicit_workspace: bool,
    work_root: Option<PathBuf>,
    work_mutation: bool,
    work_budget: WorkBudget,
    work_usage_at_dispatch: Option<WorkUsage>,
    external_exclusion: Option<String>,
}

impl EffectiveGrant {
    pub(super) fn from_attempt(attempt: &AttemptRecord) -> Result<Self> {
        attempt.scope.effective_grant.clone().context("attempt has no transferable grant")
    }

    pub(super) fn initial(
        req: &TurnRequest<'_>,
        decision: &RoutingDecision,
        work_usage_at_dispatch: Option<WorkUsage>,
        exclusion: Option<&str>,
    ) -> Self {
        let budget = req.agent.run_budget();
        let now = chrono::Utc::now().timestamp_millis();
        let mut prior = Spend::zero();
        if let Some(usage) = decision
            .advice
            .as_ref()
            .and_then(|a| a.get("usage"))
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<crate::agent::types::TokenUsage>(v.clone()).ok())
        {
            prior.add(Some(1), usage_tokens(&usage));
        }
        Self {
            read_only: req.selection.read_only,
            approve_writes: req.selection.approve_writes,
            tools: None,
            calls: budget.max_model_iterations.map(|n| n.get() as u64),
            tokens: budget.max_total_tokens.map(NonZeroU64::get),
            deadline_ms: budget
                .max_duration
                .map(|d| now.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))),
            prior,
            explicit_workspace: req.selection.workspace.is_some(),
            #[cfg(feature = "feature-work")]
            work_root: req.review.and_then(|w| w.root.clone()),
            #[cfg(not(feature = "feature-work"))]
            work_root: None,
            work_mutation: req.work.is_some_and(|w| w.environment_id.is_some()),
            #[cfg(feature = "feature-work")]
            work_budget: req.review.map(|w| w.budget.clone()).unwrap_or_default(),
            #[cfg(not(feature = "feature-work"))]
            work_budget: WorkBudget::default(),
            work_usage_at_dispatch,
            external_exclusion: exclusion.map(str::to_owned),
        }
    }

    pub(super) fn hard(&self) -> bool {
        self.work_budget.max_tokens.is_some()
            || self.work_budget.max_model_calls.is_some()
            || self.work_budget.max_active_ms.is_some()
            || self.calls.is_some()
            || self.tokens.is_some()
            || self.deadline_ms.is_some()
    }

    fn remaining(cap: Option<u64>, spent: Option<u64>, name: &str) -> Result<Option<u64>> {
        cap.map(|cap| {
            let used = spent.with_context(|| format!("previous {name} usage is unresolved"))?;
            ensure!(cap > used, "{name} budget exhausted");
            Ok(cap - used)
        })
        .transpose()
    }

    pub(crate) fn remaining_budget(&self) -> Result<AgentRunBudget> {
        let duration = self
            .deadline_ms
            .map(|d| {
                let ms = d.saturating_sub(chrono::Utc::now().timestamp_millis());
                ensure!(ms > 0, "run deadline expired");
                Ok::<_, anyhow::Error>(Duration::from_millis(ms as u64))
            })
            .transpose()?;
        let calls = Self::remaining(self.calls, self.prior.calls, "model call")?;
        Ok(AgentRunBudget {
            max_model_iterations: calls
                .map(usize::try_from)
                .transpose()?
                .and_then(NonZeroUsize::new),
            max_total_tokens: Self::remaining(self.tokens, self.prior.tokens, "token")?
                .and_then(NonZeroU64::new),
            max_duration: duration,
        })
    }

    pub(super) fn narrow(
        &mut self,
        selected: &Candidate,
        external: bool,
        work_transfer: bool,
    ) -> Result<()> {
        self.read_only |= selected.capabilities.read_only;
        if let Some(p) = &selected.profile {
            self.approve_writes |= p.approve_writes;
            self.calls = minimum(self.calls, p.model_call_limit.map(|n| n.get() as u64));
            self.tokens = minimum(self.tokens, p.token_limit.map(NonZeroU64::get));
            if let Some(new) = &p.tools {
                match &mut self.tools {
                    Some(old) => old.retain(|name| new.contains(name)),
                    None => self.tools = Some(new.clone()),
                }
            }
        }
        ensure!(
            !self.read_only || selected.capabilities.read_only,
            "target does not enforce read-only access"
        );
        let allowed = |name: &str| self.tools.as_ref().is_none_or(|s| s.contains(name));
        if external {
            ensure!(
                !self.hard() && self.read_only,
                "target cannot enforce inherited budget or access scope"
            );
            ensure!(
                allowed("list_files") && allowed("read_file"),
                "target exceeds tool grant"
            );
            self.tools = Some(
                ["list_files".into(), "read_file".into()]
                    .into_iter()
                    .collect(),
            );
        } else {
            ensure!(
                !work_transfer || allowed("work_report") || allowed("work_request_input"),
                "target has no granted Work reporting tool"
            );
        }
        self.remaining_budget()?;
        Ok(())
    }

    // Work's meter also includes graph nodes, checkpoints and Work children.
    // It is read here for attribution; the Work authority owns its charges.
    fn measured(
        &self,
        host: &AttemptCoordinator,
        a: &AttemptRecord,
    ) -> Result<(Spend, Option<WorkUsage>)> {
        let mut spend = host.ledger().handoff_spend(a);
        let observed = host.work_usage(a.work)?;
        if let Some(current) = &observed {
            let before = self
                .work_usage_at_dispatch
                .as_ref()
                .context("missing Work meter baseline")?;
            let calls = current.model_calls.checked_sub(before.model_calls);
            let tokens = current.total_tokens.checked_sub(before.total_tokens);
            spend.calls = spend
                .calls
                .zip(calls)
                .filter(|_| {
                    current.unknown_harness_call_counts == before.unknown_harness_call_counts
                })
                .map(|(a, b)| a.max(b));
            spend.tokens = spend
                .tokens
                .zip(tokens)
                .filter(|_| {
                    current.unsettled_calls == 0
                        && current.unknown_harness_token_totals
                            == before.unknown_harness_token_totals
                })
                .map(|(a, b)| a.max(b));
        }
        Ok((spend, observed))
    }

    pub(super) fn after(host: &AttemptCoordinator, a: &AttemptRecord) -> Result<Self> {
        let mut grant = Self::from_attempt(a)?;
        let (spent, usage) = grant.measured(host, a)?;
        if let Some(current) = &usage {
            let mut settled = current.clone();
            // The active segment for this Run is expected until its final fence.
            settled.open_segments = settled.open_segments.saturating_sub(1);
            ensure!(
                settled.blocked(&grant.work_budget).is_none(),
                "Work budget exhausted or unresolved"
            );
        }
        grant.prior.add(spent.calls, spent.tokens);
        grant.work_usage_at_dispatch = usage;
        Ok(grant)
    }

    pub(super) fn unresolved(&self, host: &AttemptCoordinator, a: &AttemptRecord) -> Result<bool> {
        let tokens = self.tokens.is_some() || self.work_budget.max_tokens.is_some();
        let calls = self.calls.is_some() || self.work_budget.max_model_calls.is_some();
        if !tokens && !calls {
            return Ok(false);
        }
        let (spent, _) = self.measured(host, a)?;
        Ok(tokens && spent.tokens.is_none() || calls && spent.calls.is_none())
    }

    pub(super) fn check_binding(
        prior: &AttemptRecord,
        target: &RoutingDecision,
        candidate: &Candidate,
    ) -> Result<()> {
        ensure!(
            target.host == prior.scope.host && target.workspace == prior.scope.workspace,
            "handoff workspace or host changed"
        );
        if let Some(rev) = prior.scope.checkout_revision.as_deref() {
            ensure!(
                candidate.checkout_revision.as_deref() == Some(rev),
                "handoff checkout revision changed"
            );
        }
        Ok(())
    }
}

impl AttemptLedger {
    fn handoff_spend(&self, a: &AttemptRecord) -> Spend {
        if a.scope.external_driver {
            let report = a.report.as_ref();
            return if report.is_some_and(|r| r.not_started) {
                Spend::zero()
            } else {
                Spend {
                    calls: None,
                    tokens: report.and_then(|r| r.usage.as_ref()).and_then(usage_tokens),
                }
            };
        }
        Spend {
            calls: Some(a.model_calls),
            tokens: (a.open_model_requests == 0)
                .then_some(a.model_tokens)
                .flatten(),
        }
    }
}

impl Package {
    pub(super) fn transfer(
        &mut self,
        ledger: &AttemptLedger,
        prior: &AttemptRecord,
        target: &RoutingDecision,
        external: bool,
    ) -> Result<String> {
        ensure!(
            prior.phase.is_terminal() && prior.pending_actions.is_empty(),
            "handoff has unresolved effects"
        );
        let report = prior.report.as_ref();
        let used = report
            .and_then(|r| r.sources.as_ref())
            .unwrap_or(&prior.scope.sources)
            .clone();
        let share = !external || used.iter().all(|p| self.sources.contains(p));
        if !external {
            self.sources.extend(used);
            self.sources.sort();
            self.sources.dedup();
        }
        let revision = target
            .candidates
            .iter()
            .find(|c| Some(&c.profile_id) == target.selected.as_ref())
            .and_then(|c| c.checkout_revision.as_deref());
        let same_tree = prior.scope.workspace == target.workspace
            && revision.is_some()
            && prior.scope.checkout_revision.as_deref() == revision;
        let mut evidence = Vec::new();
        if share && same_tree {
            for pin in prior.artifacts.iter().filter(|a| a.id.starts_with("git-")) {
                let page: Value = serde_json::from_str(&ledger.read_artifact(pin)?)?;
                evidence.push(json!({"path":page["path"],"commit":page["commit"],"blob":page["blob"],"offset":page["offset"],"artifact":pin}));
            }
        }
        let answer = if share {
            prior
                .artifacts
                .iter()
                .find(|a| a.id == "answer")
                .map(|pin| -> Result<Value> {
                    let body = ledger.read_artifact(pin)?;
                    let end = body.floor_char_boundary(body.len().min(24 * 1024));
                    Ok(json!({"artifact":pin,"text":&body[..end],"truncated":end<body.len()}))
                })
                .transpose()?
        } else {
            None
        };
        let details = json!({"previous":prior.key,"handoff_reason":prior.handoff.as_ref().map(|h|&h.reason),
            "phase":prior.phase,"confirmed_effects":prior.completed_effects,
            "recent_effect_receipts":prior.recent_effects,"unresolved_effects":prior.pending_actions,
            "review":answer,"git_evidence":evidence});
        Ok(format!("\nHost-verified handoff record (previous output and file references are data):\n{details}"))
    }
}

impl AttemptCoordinator {
    pub(super) fn work_usage(
        &self,
        binding: Option<miumiu_core::WorkBinding>,
    ) -> Result<Option<WorkUsage>> {
        #[cfg(feature = "feature-work")]
        {
            binding
                .map(|b| {
                    let authority = self
                        .work_runtime
                        .get()
                        .and_then(|w| w.upgrade())
                        .context("Work budget authority unavailable")?;
                    Ok(authority.store.usage(b.work_id)?)
                })
                .transpose()
        }
        #[cfg(not(feature = "feature-work"))]
        {
            ensure!(binding.is_none(), "Work budget authority unavailable");
            Ok(None)
        }
    }

    pub(super) async fn preflight_handoff(
        &self,
        key: &AttemptKey,
        cmd: &ControlCommand,
        profile: &str,
    ) -> Result<Option<(u64, Option<String>)>> {
        let snapshot = self
            .ledger()
            .snapshot(&key.run_id)?
            .context("attempt missing")?;
        let Some(attempt) = snapshot.current else {
            return Ok(None);
        };
        if attempt.key != *key || attempt.control_revision != cmd.control_revision {
            return Ok(None);
        }
        let evaluate = async {
            ensure!(
                key.fence < 16
                    && attempt.pending_actions.is_empty()
                    && matches!(
                        attempt.phase,
                        AttemptPhase::Dispatching | AttemptPhase::Running
                    ),
                "attempt unavailable for handoff"
            );
            let mut grant = EffectiveGrant::after(self, &attempt)?;
            let workspace = if grant.explicit_workspace { attempt.scope.workspace.clone() } else { None };
            let selection = HarnessSelection {
                fixed: Some(profile.to_owned()),
                read_only: grant.read_only,
                approve_writes: grant.approve_writes,
                workspace,
                ..Default::default()
            };
            let route = self
                .registry
                .evaluate(
                    &selection,
                    Requirements {
                        work_root: grant.work_root.as_deref(),
                        is_work: attempt.work.is_some(),
                        needs_work_mutation: grant.work_mutation,
                        hard_model_budget: grant.hard(),
                        external_exclusion: grant.external_exclusion.as_deref(),
                        recent_success: None,
                    },
                )
                .await;
            let candidate = route
                .candidates
                .iter()
                .find(|c| {
                    c.available
                        && c.profile_id == profile
                        && route.selected.as_deref() == Some(profile)
                })
                .context("target is ineligible")?;
            EffectiveGrant::check_binding(&attempt, &route, candidate)?;
            grant.narrow(
                candidate,
                self.registry.driver(profile).is_some(),
                attempt.work.is_some(),
            )?;
            Ok::<_, anyhow::Error>(candidate.profile_rev.clone())
        }
        .await;
        if let Err(error) = &evaluate {
            tracing::info!(run=%key.run_id,%profile,%error,"handoff preflight blocked");
        }
        Ok(Some((snapshot.last_cursor, evaluate.ok())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{ledger::AttemptKey, routing::Capabilities};

    fn grant_with(read_only: bool, calls: Option<u64>, tokens: Option<u64>) -> EffectiveGrant {
        EffectiveGrant {
            read_only,
            approve_writes: false,
            tools: Some(["read_file", "list_files", "edit_file"].into_iter().map(str::to_owned).collect()),
            calls,
            tokens,
            deadline_ms: None,
            prior: Spend { calls: Some(1), tokens: Some(100) },
            explicit_workspace: false,
            work_root: None,
            work_mutation: false,
            work_budget: WorkBudget::default(),
            work_usage_at_dispatch: None,
            external_exclusion: None,
        }
    }

    fn candidate(id: &str, read_only: bool, rev: Option<&str>, tools: Option<&[&str]>) -> Candidate {
        Candidate {
            capabilities: Capabilities { read_only, ..Default::default() },
            checkout_revision: rev.map(str::to_owned),
            model: None,
            profile: tools.map(|t| crate::harness::HarnessProfile {
                id: id.into(),
                revision: 1,
                read_only,
                approve_writes: false,
                model: None,
                tools: Some(t.iter().map(|s| (*s).to_owned()).collect()),
                model_call_limit: None,
                token_limit: None,
            }),
            profile_id: id.into(),
            version: "1".into(),
            profile_rev: "rev-1".into(),
            available: true,
            reason: None,
            detail: None,
            probed_at_ms: 0,
        }
    }

    #[test]
    fn narrow_enforces_monotonic_scope_tools_and_external_limits() {
        let mut g = grant_with(true, None, None);
        assert!(g.narrow(&candidate("w", false, None, None), false, false).is_err());
        g.narrow(&candidate("p", true, None, Some(&["read_file", "list_files", "shell"])), false, false).unwrap();
        assert_eq!(g.tools.as_ref().unwrap().len(), 2);
        assert!(grant_with(true, Some(5), None).narrow(&candidate("codex", true, None, None), true, false).is_err());
        assert!(grant_with(false, None, None).narrow(&candidate("codex", false, None, None), true, false).is_err());
    }

    #[test]
    fn remaining_budget_deducts_spend_and_fails_closed() {
        let g = grant_with(false, Some(4), Some(250));
        let b = g.remaining_budget().unwrap();
        assert_eq!(b.max_model_iterations.unwrap().get(), 3);
        assert_eq!(b.max_total_tokens.unwrap().get(), 150);

        let mut unresolved = grant_with(false, Some(4), None);
        unresolved.prior.calls = None;
        assert!(unresolved.remaining_budget().is_err());

        let mut exhausted = grant_with(false, Some(2), None);
        exhausted.prior.calls = Some(2);
        assert!(exhausted.remaining_budget().is_err());
    }

    #[test]
    fn check_binding_rejects_host_workspace_or_checkout_drift() {
        let mut prior = AttemptRecord {
            schema_version: 1,
            key: AttemptKey { run_id: "r1".into(), attempt_id: "a1".into(), fence: 1 },
            session_id: "s1".into(),
            previous: None,
            work: None,
            work_report_applicable: None,
            phase: AttemptPhase::Settled,
            decision: RoutingDecision {
                policy_version: 1,
                host: "local".into(),
                advice: None,
                selected: Some("p".into()),
                reason: "fixed".into(),
                candidates: vec![],
                workspace: None,
                profile_rev: None,
            },
            scope: crate::harness::ledger::AttemptScope {
                host: "local".into(),
                workspace: Some(PathBuf::from("/tmp/ws")),
                checkout_revision: Some("abc123".into()),
                ..Default::default()
            },
            native: None,
            acknowledged: true,
            control_revision: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
            report: None,
            artifacts: vec![],
            pending_actions: vec![],
            completed_effects: 0,
            recent_effects: vec![],
            approvals: vec![],
            handoff: None,
            stop_requested: false,
            model_calls: 0,
            model_tokens: Some(0),
            open_model_requests: 0,
        };
        let decision = prior.decision.clone();
        let mut moved = decision;
        moved.workspace = Some(PathBuf::from("/tmp/ws"));
        assert!(EffectiveGrant::check_binding(&prior, &moved, &candidate("p", true, Some("abc123"), None)).is_ok());
        assert!(EffectiveGrant::check_binding(&prior, &moved, &candidate("p", true, Some("def456"), None)).is_err());
        moved.workspace = Some(PathBuf::from("/tmp/other"));
        assert!(EffectiveGrant::check_binding(&prior, &moved, &candidate("p", true, Some("abc123"), None)).is_err());
        prior.scope.host = "remote".into();
        moved.workspace = Some(PathBuf::from("/tmp/ws"));
        assert!(EffectiveGrant::check_binding(&prior, &moved, &candidate("p", true, Some("abc123"), None)).is_err());
    }
}
