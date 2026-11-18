//! A successor inherits the host's effective grant and the spent portion of
//! every preceding fence. Target selection can only narrow that authority.
use super::{
    ledger::{AttemptKey, AttemptLedger, AttemptPhase, AttemptRecord, ControlCommand},
    routing::Requirements,
    AttemptCoordinator, Candidate, HarnessSelection, RoutingDecision, TurnRequest,
};
use crate::{
    agent::types::AgentRunBudget,
    work::{WorkBudget, WorkUsage},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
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

fn tokens(usage: &Value) -> Option<u64> {
    let parts = usage["input_tokens"]
        .as_u64()?
        .checked_add(usage["output_tokens"].as_u64()?)?;
    Some(parts.max(usage["total_tokens"].as_u64()?))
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
        serde_json::from_value(attempt.scope["effective_grant"].clone())
            .context("attempt has no transferable grant")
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
        if let Some(advice) = &decision.advice {
            prior.add(Some(1), tokens(&advice["usage"]));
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
            work_root: req.review.and_then(|w| w.root.clone()),
            work_mutation: req.work.is_some_and(|w| w.environment_id.is_some()),
            work_budget: req.review.map(|w| w.budget.clone()).unwrap_or_default(),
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
        has_delegate: bool,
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
                !has_delegate && allowed("list_files") && allowed("read_file"),
                "target exceeds tool grant"
            );
            self.tools = Some(
                ["list_files".into(), "read_file".into()]
                    .into_iter()
                    .collect(),
            );
        } else {
            ensure!(
                !has_delegate
                    || ["delegate", "list_files", "read_file"]
                        .into_iter()
                        .all(allowed),
                "target cannot honor the child grant"
            );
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
        let mut spend = host.ledger().handoff_spend(a)?;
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
            target.host == prior.scope["host"]
                && serde_json::to_value(&target.workspace)? == prior.scope["workspace"],
            "handoff workspace or host changed"
        );
        if let Some(rev) = prior.scope["checkout_revision"].as_str() {
            ensure!(
                candidate.checkout_revision.as_deref() == Some(rev),
                "handoff checkout revision changed"
            );
        }
        Ok(())
    }
}

impl AttemptLedger {
    fn handoff_spend(&self, a: &AttemptRecord) -> Result<Spend> {
        if a.scope["external_driver"] == true {
            let report = a.report.as_ref().unwrap_or(&Value::Null);
            return Ok(if report["not_started"] == true {
                Spend::zero()
            } else {
                Spend {
                    calls: None,
                    tokens: tokens(&report["usage"]),
                }
            });
        }
        let mut spend = Spend::zero();
        let mut requests = BTreeSet::new();
        let mut children = BTreeSet::new();
        let mut cursor = 0;
        // Bound this observation to the head that was present at entry. Control
        // admission separately checks the same cursor in its MMDB transaction.
        let end = self
            .snapshot(&a.key.run_id)?
            .context("missing attempt Run")?
            .last_cursor;
        while cursor < end {
            let page = self.events(&a.key.run_id, cursor, 128)?;
            ensure!(!page.is_empty(), "attempt event history is incomplete");
            cursor = page.last().unwrap().cursor;
            for event in page
                .into_iter()
                .take_while(|e| e.cursor <= end)
                .filter(|e| e.key.as_ref() == Some(&a.key))
            {
                match event.kind.as_str() {
                    "model_request_intent" => {
                        let id = event
                            .source_event_id
                            .context("model intent has no identity")?;
                        ensure!(requests.insert(id), "repeated model intent");
                        spend.add(Some(1), Some(0));
                    }
                    "model_response" => {
                        let id = event.payload["request_id"]
                            .as_str()
                            .context("response has no request")?;
                        ensure!(requests.remove(id), "model response has no matching intent");
                        spend.add(Some(0), tokens(&event.payload["actual_usage"]));
                    }
                    "child_reserved" => {
                        let id = event.payload["child_run_id"]
                            .as_str()
                            .context("child reservation has no identity")?;
                        ensure!(children.insert(id.to_owned()), "repeated child reservation");
                    }
                    "child_usage" => {
                        let id = event.payload["child_run_id"]
                            .as_str()
                            .context("child usage has no identity")?;
                        ensure!(
                            children.remove(id),
                            "child usage has no matching reservation"
                        );
                        spend.add(
                            event.payload["model_calls"].as_u64(),
                            tokens(&event.payload["usage"]),
                        );
                    }
                    _ => {}
                }
            }
        }
        if !requests.is_empty() {
            spend.tokens = None;
        }
        if !children.is_empty() {
            spend.calls = None;
            spend.tokens = None;
        }
        Ok(spend)
    }
}

impl AttemptCoordinator {
    pub(super) fn work_usage(
        &self,
        binding: Option<miumiu_core::WorkBinding>,
    ) -> Result<Option<WorkUsage>> {
        binding
            .map(|b| {
                let authority = self
                    .work_runtime
                    .get()
                    .and_then(|w| w.upgrade())
                    .context("Work budget authority unavailable")?;
                Ok(authority.engine.store.usage(b.work_id)?)
            })
            .transpose()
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
                    && attempt.scope["parent"].is_null()
                    && attempt.pending_actions.is_empty()
                    && matches!(
                        attempt.phase,
                        AttemptPhase::Dispatching | AttemptPhase::Running
                    ),
                "attempt unavailable for handoff"
            );
            let mut grant = EffectiveGrant::after(self, &attempt)?;
            let workspace = if grant.explicit_workspace {
                serde_json::from_value(attempt.scope["workspace"].clone())?
            } else {
                None
            };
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
                !attempt.scope["delegate"].is_null(),
                attempt.work.is_some(),
            )?;
            if !attempt.scope["delegate"].is_null() {
                let child: super::delegate::GrantRevision =
                    serde_json::from_value(attempt.scope["delegate"].clone())?;
                let selection = HarnessSelection {
                    fixed: Some(child.profile.clone()),
                    workspace: Some(child.workspace.clone()),
                    read_only: true,
                    ..Default::default()
                };
                let child_route = self
                    .registry
                    .evaluate(
                        &selection,
                        Requirements {
                            work_root: None,
                            is_work: false,
                            needs_work_mutation: false,
                            hard_model_budget: grant.hard(),
                            external_exclusion: None,
                            recent_success: None,
                        },
                    )
                    .await;
                ensure!(
                    child_route.selected.as_ref() == Some(&child.profile)
                        && child_route.candidates.iter().any(|c| c.available
                            && c.profile_rev == child.revision
                            && c.checkout_revision.as_deref() == Some(&child.checkout)),
                    "delegated profile or checkout changed"
                );
            }
            Ok::<_, anyhow::Error>(candidate.profile_rev.clone())
        }
        .await;
        if let Err(error) = &evaluate {
            tracing::info!(run=%key.run_id,%profile,%error,"handoff preflight blocked");
        }
        Ok(Some((snapshot.last_cursor, evaluate.ok())))
    }
}
