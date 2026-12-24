//! A successor inherits the host's effective scope grant and spent portion
//! of every preceding fence. Target selection can only narrow that authority.
use super::{
    disclosure::Package,
    driver::{DriverInputKind, DriverModes, DriverTraits, ToolActivity, WorkspaceNeed},
    ledger::{usage_tokens, ApprovalPhase, AttemptEffects, AttemptKey, AttemptLedger, AttemptPhase, AttemptRecord, AttemptReport, AttemptScope, ControlCommand, RestartPolicy, Spend},
    round::RoundMeter,
    routing::{ask_within, Requirements},
    AttemptCoordinator, Candidate, HarnessSelection, RoutingDecision, TurnRequest,
};
use crate::agent::types::AgentRunBudget;
use miumiu_contracts::{permission::InteractionMode, work::WorkBudget};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{num::{NonZeroU64, NonZeroUsize}, time::Duration};

fn minimum<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

impl AttemptScope {
    pub(super) fn initial_grant(
        req: &TurnRequest<'_>,
        decision: &RoutingDecision,
        owner_meter_at_dispatch: Option<Spend>,
        exclusion: Option<&str>,
    ) -> Self {
        let budget = req.agent.run_budget();
        let limits = req.round.as_ref().map(|r| r.owner.limits());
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
            // The widest mode; admission narrows it to the candidate's.
            mode: Default::default(),
            calls: budget.max_model_iterations.map(|n| n.get() as u64),
            tokens: budget.max_total_tokens.map(NonZeroU64::get),
            deadline_ms: budget
                .max_duration
                .map(|d| now.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))),
            prior,
            explicit_workspace: req.selection.workspace.is_some(),
            work_root: limits.and_then(|l| l.root.clone()),
            owner_budget: limits.map(|l| l.budget.clone()).unwrap_or_default(),
            work_mutation: limits.is_some_and(|l| l.mutation),
            owner_meter_at_dispatch,
            external_exclusion: exclusion.map(str::to_owned),
            ..Default::default()
        }
    }

    pub(super) fn bind_attempt(
        &mut self,
        req: &TurnRequest<'_>,
        selected: &Candidate,
        decision: &RoutingDecision,
        package: &Package,
        driver: &DriverTraits,
        standing_orders_digest: Option<String>,
    ) -> Result<()> {
        self.run = Some(req.run.clone());
        self.parent = req.parent.as_ref().and_then(|p| p.attempt.clone());
        self.root_session = req.parent.as_ref().map(|p| p.root_session.clone());
        self.restart = RestartPolicy {
            in_process: driver.in_process,
            observable: driver.observable,
            effects: if self.mode.interaction == InteractionMode::Plan { AttemptEffects::ReadOnly } else { AttemptEffects::MayWrite },
        };
        self.unmetered = !driver.meters_model_calls;
        self.checkout_revision = selected.checkout_revision.clone();
        self.host = decision.host.clone();
        self.sources = package.sources.clone();
        self.epoch = package.epoch;
        self.disclose_history = req.selection.disclose_history;
        self.disclose_standing_orders = req.selection.disclose_standing_orders;
        self.standing_orders_digest = standing_orders_digest;
        self.workspace = decision.workspace.clone();
        self.work = req.run.work;
        self.spec_revision = req.round.as_ref().map(|r| r.input.spec_revision);
        self.control_revision = req.round.as_ref().map(|r| r.input.control_revision);
        self.input_digest = Some(blake3::hash(&serde_json::to_vec(req.canonical)?).to_hex().to_string());
        self.context_digest = Some(blake3::hash(package.prompt.as_bytes()).to_hex().to_string());
        Ok(())
    }

    /// Whether the grant limits tokens or model calls, which only a driver
    /// whose model calls the daemon meters can keep. A deadline and a
    /// round's active time stop any driver.
    pub(super) fn hard(&self) -> bool {
        self.owner_budget.max_tokens.is_some()
            || self.owner_budget.max_model_calls.is_some()
            || self.calls.is_some()
            || self.tokens.is_some()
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
            max_model_iterations: calls.map(usize::try_from).transpose()?.and_then(NonZeroUsize::new),
            max_total_tokens: Self::remaining(self.tokens, self.prior.tokens, "token")?.and_then(NonZeroU64::new),
            max_duration: duration,
        })
    }

    pub(super) fn narrow(&mut self, selected: &Candidate, driver: &DriverTraits, work_transfer: bool) -> Result<()> {
        ensure!(selected.mode.interaction <= self.mode.interaction, "target does not enforce read-only access");
        ensure!(selected.mode.runtime <= self.mode.runtime, "target runs a wider runtime mode than its grant");
        self.mode = selected.mode;
        if let Some(p) = &selected.profile {
            self.calls = minimum(self.calls, p.model_call_limit.map(|n| n.get() as u64));
            self.tokens = minimum(self.tokens, p.token_limit.map(NonZeroU64::get));
            if let Some(new) = &p.tools {
                match &mut self.tools {
                    Some(old) => old.retain(|name| new.contains(name)),
                    None => self.tools = Some(new.clone()),
                }
            }
        }
        let plan = self.mode.interaction == InteractionMode::Plan;
        let allowed = |name: &str| self.tools.as_ref().is_none_or(|s| s.contains(name));
        let unenforced = "target cannot enforce inherited budget or access scope";
        if !driver.meters_model_calls {
            ensure!(!self.hard(), unenforced);
        }
        // An in-process target reports Work through the host's tools; any
        // other gives an answer its round's owner settles.
        if driver.in_process {
            ensure!(!work_transfer || allowed("work_report") || allowed("work_request_input"), "target has no granted Work reporting tool");
        }
        if driver.modes == DriverModes::PlanOnly {
            ensure!(plan, unenforced);
        }
        // A reviewer reads the pinned checkout through its own list_files
        // and read_file; a grant that names its tools must name those.
        if driver.workspace == WorkspaceNeed::PinnedCheckout {
            ensure!(allowed("list_files") && allowed("read_file"), "target exceeds tool grant");
        }
        self.remaining_budget()?;
        Ok(())
    }

    // The round's meter also counts its graph nodes, checkpoints and
    // children. It is read here for attribution; the round's owner keeps its
    // charges. Only an attempt the daemon does not meter leaves the round a
    // count it cannot settle, and the ledger already counts that attempt's
    // calls, and its tokens until it reports them, as unknown.
    fn measured(&self, host: &AttemptCoordinator, a: &AttemptRecord) -> Result<(Spend, Option<RoundMeter>)> {
        let mut spend = host.ledger().handoff_spend(a);
        let meter = host.round_meter(a.work, &self.owner_budget)?;
        if let Some(current) = &meter {
            let before = self.owner_meter_at_dispatch.context("missing round meter baseline")?;
            let since = |now: Option<u64>, then: Option<u64>| now.zip(then).and_then(|(now, then)| now.checked_sub(then));
            let calls = since(current.settled.calls, before.calls);
            let tokens = since(current.settled.tokens, before.tokens).filter(|_| !current.in_flight);
            spend.calls = spend.calls.zip(calls).map(|(a, b)| a.max(b));
            spend.tokens = spend.tokens.zip(tokens).map(|(a, b)| a.max(b));
        }
        Ok((spend, meter))
    }

    pub(super) fn after(host: &AttemptCoordinator, a: &AttemptRecord) -> Result<Self> {
        let mut scope = a.scope.clone();
        let (spent, meter) = scope.measured(host, a)?;
        ensure!(meter.is_none_or(|m| !m.exhausted), "Work budget exhausted or unresolved");
        scope.prior.add(spent.calls, spent.tokens);
        scope.owner_meter_at_dispatch = meter.map(|m| m.settled);
        Ok(scope)
    }

    /// A successor works in its predecessor's workspace on the same host. A
    /// round's successor reads the commit its predecessor pinned; a chat
    /// turn's successor pins that commit too, unless it pins none and reads
    /// the workspace as it is now (the builtin in chat).
    pub(super) fn check_binding(prior: &AttemptRecord, target: &RoutingDecision, candidate: &Candidate) -> Result<()> {
        ensure!(target.host == prior.scope.host && target.workspace == prior.scope.workspace, "handoff workspace or host changed");
        if let Some(rev) = prior.scope.checkout_revision.as_deref() {
            let reads_now = prior.work.is_none() && candidate.checkout_revision.is_none();
            ensure!(reads_now || candidate.checkout_revision.as_deref() == Some(rev), "handoff checkout revision changed");
        }
        Ok(())
    }
}

impl AttemptLedger {
    /// What the attempt `a` spent itself, the agent calls of its actions
    /// included.
    fn handoff_spend(&self, a: &AttemptRecord) -> Spend {
        let mut spend = if a.scope.unmetered {
            let report = a.report.as_ref();
            if report.is_some_and(AttemptReport::never_started) {
                Spend::zero()
            } else {
                Spend { calls: None, tokens: report.and_then(|r| r.usage.as_ref()).and_then(usage_tokens) }
            }
        } else {
            Spend { calls: Some(a.model_calls), tokens: (a.open_model_requests == 0).then_some(a.model_tokens).flatten() }
        };
        spend.add(a.child_spend.calls, a.child_spend.tokens);
        spend
    }

    /// What the attempts of the run `run` spent, the agent calls of their
    /// actions included: what its current attempt inherited from those
    /// before it (`prior`) and spent itself; nothing before it dispatched
    /// one.
    pub(crate) fn run_spend(&self, run: &str) -> Result<Spend> {
        let Some(current) = self.current(run)? else {
            return Ok(Spend::zero());
        };
        let mut spent = current.scope.prior;
        let own = self.handoff_spend(&current);
        spent.add(own.calls, own.tokens);
        Ok(spent)
    }
}

impl Package {
    pub(super) fn transfer(&mut self, ledger: &AttemptLedger, prior: &AttemptRecord, target: &RoutingDecision, input: DriverInputKind) -> Result<String> {
        ensure!(prior.phase.is_terminal() && prior.pending_actions.is_empty(), "handoff has unresolved effects");
        let external = input == DriverInputKind::DisclosedText;
        let report = prior.report.as_ref();
        let used = report.and_then(|r| r.sources.as_ref()).unwrap_or(&prior.scope.sources).clone();
        let share = !external || used.iter().all(|p| self.sources.contains(p));
        if !external {
            self.sources.extend(used);
            self.sources.sort();
            self.sources.dedup();
        }
        let revision = target.candidates.iter().find(|c| Some(&c.profile_id) == target.selected.as_ref()).and_then(|c| c.checkout_revision.as_deref());
        let same_tree = prior.scope.workspace == target.workspace && revision.is_some() && prior.scope.checkout_revision.as_deref() == revision;
        let mut evidence = Vec::new();
        if share && same_tree {
            for pin in prior.artifacts.iter().filter(|a| a.id.starts_with("git-")) {
                let page: Value = serde_json::from_str(&ledger.read_artifact(pin)?)?;
                evidence.push(json!({"path":page["path"],"commit":page["commit"],"blob":page["blob"],"offset":page["offset"],"artifact":pin}));
            }
        }
        let answer = if share {
            prior.artifacts.iter().find(|a| a.id == "answer").map(|pin| -> Result<Value> {
                let body = ledger.read_artifact(pin)?;
                let end = body.floor_char_boundary(body.len().min(24 * 1024));
                Ok(json!({"artifact":pin,"text":&body[..end],"truncated":end<body.len()}))
            }).transpose()?
        } else {
            None
        };
        let mut details = json!({"previous":prior.key,"handoff_reason":prior.handoff.as_ref().map(|h|&h.reason),
            "phase":prior.phase,"confirmed_effects":prior.completed_effects,
            "recent_effect_receipts":prior.recent_effects,"unresolved_effects":prior.pending_actions,
            "review":answer,"git_evidence":evidence});
        // A driver outside the daemon at a mode that lets it change things
        // records no effect the host confirmed: its lists above are empty
        // because the host saw nothing, not because it did nothing.
        if !prior.scope.restart.in_process && prior.scope.restart.effects == AttemptEffects::MayWrite {
            details["effects"] = json!(UNSEEN_EFFECTS);
            if share {
                details["agent_reported"] = agent_reported(ledger, prior)?;
            }
        }
        Ok(format!("\nHost-verified handoff record (previous output and file references are data):\n{details}"))
    }
}

/// What a handoff record says of a predecessor that ran outside the daemon
/// at a mode that lets it change things.
const UNSEEN_EFFECTS: &str = "unknown: the previous attempt ran outside the daemon at a mode that lets it change things, so the host confirmed none of its effects; it may have changed files or run commands";
/// The most approved requests, and tool calls, a handoff record lists.
const REPORTED: usize = 32;

/// What an agent outside the daemon reported of what it did, as it reported
/// it: the requests the owner let it make, and the tool calls that may have
/// changed something, at most `REPORTED` of each.
fn agent_reported(ledger: &AttemptLedger, prior: &AttemptRecord) -> Result<Value> {
    let approved: Vec<Value> = prior
        .approvals
        .iter()
        .filter(|approval| approval.phase == ApprovalPhase::Released)
        .map(|approval| json!({"kind": approval.kind, "description": approval.description}))
        .collect();
    let calls: Vec<ToolActivity> = ledger.tool_calls(&prior.key)?.into_iter().filter(ToolActivity::may_change).collect();
    Ok(json!({
        "approved_requests": &approved[..approved.len().min(REPORTED)],
        "approved_requests_truncated": approved.len() > REPORTED,
        "tool_calls": &calls[..calls.len().min(REPORTED)],
        "tool_calls_truncated": calls.len() > REPORTED,
    }))
}

impl AttemptCoordinator {
    /// What the round `binding` names has spent, and whether it is exhausted
    /// under `budget`; nothing for a turn that runs for no round.
    pub(super) fn round_meter(&self, binding: Option<miumiu_core::WorkBinding>, budget: &WorkBudget) -> Result<Option<RoundMeter>> {
        binding
            .map(|round| self.rounds().context("Work budget authority unavailable")?.meter(round, budget))
            .transpose()
    }

    pub(super) async fn preflight_handoff(&self, key: &AttemptKey, cmd: &ControlCommand, profile: &str) -> Result<Option<(u64, Option<String>)>> {
        let snapshot = self.ledger().snapshot(&key.run_id)?.context("attempt missing")?;
        let Some(attempt) = snapshot.current else { return Ok(None) };
        if attempt.key != *key || attempt.control_revision != cmd.control_revision {
            return Ok(None);
        }
        let evaluate = async {
            ensure!(
                key.fence < 16 && attempt.pending_actions.is_empty() && matches!(attempt.phase, AttemptPhase::Dispatching | AttemptPhase::Running),
                "attempt unavailable for handoff"
            );
            let mut grant = AttemptScope::after(self, &attempt)?;
            let workspace = if grant.explicit_workspace { attempt.scope.workspace.clone() } else { None };
            let mut selection = HarnessSelection { fixed: Some(profile.to_owned()), workspace, ..Default::default() };
            ask_within(&mut selection, &grant.mode);
            let route = self
                .registry
                .evaluate(
                    &selection,
                    Requirements {
                        work_root: grant.work_root.as_deref(),
                        chat_workspace_root: attempt.work.is_none().then(|| attempt.scope.workspace.as_deref()).flatten(),
                        is_work: attempt.work.is_some(),
                        needs_work_mutation: grant.work_mutation,
                        hard_model_budget: grant.hard(),
                        external_exclusion: grant.external_exclusion.as_deref(),
                        recent_success: None,
                        // A successor runs no wider than its predecessor
                        // (`narrow`), which ran within any parent's mode.
                        parent_mode: None,
                        reach: self.registry.reach,
                    },
                )
                .await;
            let candidate = self.admit_candidate(&route, Some(&attempt), &mut grant, Some(profile), attempt.work.is_some(), false)?;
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
    use crate::harness::ledger::AttemptKey;
    use miumiu_contracts::permission::EffectiveMode;
    use std::path::PathBuf;

    fn plan(read_only: bool) -> EffectiveMode {
        let interaction = if read_only { InteractionMode::Plan } else { InteractionMode::Default };
        EffectiveMode { interaction, ..Default::default() }
    }

    fn grant_with(read_only: bool, calls: Option<u64>, tokens: Option<u64>) -> AttemptScope {
        AttemptScope {
            mode: plan(read_only),
            tools: Some(["read_file", "list_files", "edit_file"].into_iter().map(str::to_owned).collect()),
            calls,
            tokens,
            prior: Spend { calls: Some(1), tokens: Some(100) },
            ..Default::default()
        }
    }

    fn candidate(id: &str, read_only: bool, rev: Option<&str>, tools: Option<&[&str]>) -> Candidate {
        Candidate {
            driver: id.into(),
            traits: crate::harness::builtin::TRAITS,
            mode: plan(read_only),
            checkout_revision: rev.map(str::to_owned),
            model: None,
            profile: tools.map(|t| crate::harness::HarnessProfile {
                id: id.into(), revision: 1, runtime_mode: None, interaction_mode: plan(read_only).interaction, model: None,
                tools: Some(t.iter().map(|s| (*s).to_owned()).collect()), model_call_limit: None, token_limit: None,
            }),
            profile_id: id.into(), version: "1".into(), profile_rev: "rev-1".into(),
            available: true, reason: None, detail: None, probed_at_ms: 0,
        }
    }

    #[test]
    fn narrow_enforces_monotonic_scope_tools_and_external_limits() {
        let mut g = grant_with(true, None, None);
        let (builtin, review) = (&crate::harness::builtin::TRAITS, &crate::harness::drivers::PINNED_REVIEW);
        assert!(g.narrow(&candidate("w", false, None, None), builtin, false).is_err());
        g.narrow(&candidate("p", true, None, Some(&["read_file", "list_files", "shell"])), builtin, false).unwrap();
        assert_eq!(g.tools.as_ref().unwrap().len(), 2);
        assert!(grant_with(true, Some(5), None).narrow(&candidate("codex", true, None, None), review, false).is_err());
        assert!(grant_with(false, None, None).narrow(&candidate("codex", false, None, None), review, false).is_err());
    }

    /// A driver outside the daemon needs a read-only grant whatever workspace
    /// it needs; only a pinned checkout narrows the tools.
    #[test]
    fn narrow_requires_a_read_only_grant_of_a_driver_outside_the_daemon() {
        let open = DriverTraits { workspace: WorkspaceNeed::Optional, ..crate::harness::drivers::PINNED_REVIEW };
        let refused = grant_with(false, None, None).narrow(&candidate("open", false, None, None), &open, false).unwrap_err();
        assert_eq!(refused.to_string(), "target cannot enforce inherited budget or access scope");
        let mut g = grant_with(true, None, None);
        g.narrow(&candidate("open", true, None, None), &open, false).unwrap();
        assert_eq!(g.tools.as_ref().unwrap().len(), 3);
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
        let mut prior: AttemptRecord = serde_json::from_value(json!({
            "schema_version": 1,
            "key": AttemptKey { run_id: "r1".into(), attempt_id: "a1".into(), fence: 1 },
            "session_id": "s1",
            "phase": "settled",
            "decision": { "policy_version": 1, "host": "local", "selected": "p", "reason": "fixed", "candidates": [] },
            "scope": AttemptScope { host: "local".into(), workspace: Some(PathBuf::from("/tmp/ws")), checkout_revision: Some("abc123".into()), ..Default::default() },
            "acknowledged": true,
            "control_revision": 1,
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "artifacts": [],
            "pending_actions": [],
            "completed_effects": 0,
            "recent_effects": [],
            "approvals": [],
            "stop_requested": false,
            "model_calls": 0,
            "model_tokens": 0,
            "open_model_requests": 0
        })).unwrap();
        let mut moved = prior.decision.clone();
        moved.workspace = Some(PathBuf::from("/tmp/ws"));
        assert!(AttemptScope::check_binding(&prior, &moved, &candidate("p", true, Some("abc123"), None)).is_ok());
        assert!(AttemptScope::check_binding(&prior, &moved, &candidate("p", true, Some("def456"), None)).is_err());
        assert!(AttemptScope::check_binding(&prior, &moved, &candidate("p", true, None, None)).is_ok(), "a chat successor that pins nothing reads the workspace as it is");
        let mut round = prior.clone();
        round.work = Some(miumiu_core::WorkBinding { work_id: Default::default(), cycle_no: 1, assignment_id: Default::default(), assignment_generation: 1 });
        assert!(AttemptScope::check_binding(&round, &moved, &candidate("p", true, None, None)).is_err(), "a round's successor reads the pinned commit");
        moved.workspace = Some(PathBuf::from("/tmp/other"));
        assert!(AttemptScope::check_binding(&prior, &moved, &candidate("p", true, Some("abc123"), None)).is_err());
        prior.scope.host = "remote".into();
        moved.workspace = Some(PathBuf::from("/tmp/ws"));
        assert!(AttemptScope::check_binding(&prior, &moved, &candidate("p", true, Some("abc123"), None)).is_err());
    }
}
