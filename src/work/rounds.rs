//! A Work round runs as a harness attempt. This module is Work's side of the
//! harness round ports: the guards the ledger commits with a round's attempt,
//! the round's settlement from its attempt's outcome, for a slot that just
//! ended, at startup and when a reconciliation decides the attempt, and the
//! startup reconciliation of a round attempt cut off in its Work graph calls.
use super::{
    context::operation,
    graphs::{child_result, is_graph_tool, GraphCallEnd},
    model::{ExecutionRound, ReportProposal, RoundStatus},
    store::{harness_dispatch_guard, harness_result_guard, report_key, round_key},
    usage::{reserve_harness_usage, settle_harness_usage},
    *,
};
use crate::{
    harness::{
        ledger::{ActionEnd, AttemptLedger, AttemptPhase, AttemptRecord, AttemptReport, CallResult, ControlStatus, Spend},
        round::{RoundGuards, RoundMeter, RoundOwner, Rounds},
    },
    runtime::{
        context::ContextCoordinator,
        graph::engine::WorkCallSettlement,
        run::{RunEngine, RunStatus},
    },
    tools::types::ToolOutcome,
};
use miumiu_core::{WorkBinding, WorkId};
use mmdb::{NamespacedStateMutation, StateStore};
use std::{collections::HashMap, sync::Arc};

/// Work's guards for its rounds' attempts. Each reads the round's fence before
/// it examines the Work's authority, so any Work change between those reads
/// and the ledger's commit fails that commit's compare-and-swap.
pub(crate) struct WorkGuards;

impl RoundGuards for WorkGuards {
    fn dispatch_guard(&self, state: &StateStore, round: WorkBinding, run: &str) -> anyhow::Result<NamespacedStateMutation> {
        harness_dispatch_guard(state, round, run)
    }

    fn reserve_unmetered(&self, state: &StateStore, round: WorkBinding) -> anyhow::Result<NamespacedStateMutation> {
        Ok(reserve_harness_usage(state, round.work_id)?)
    }

    fn settle(
        &self,
        state: &StateStore,
        round: WorkBinding,
        run: &str,
        report: &AttemptReport,
        unmetered: bool,
    ) -> anyhow::Result<(Vec<NamespacedStateMutation>, bool)> {
        let (guard, applicable) = harness_result_guard(state, round, run)?;
        let mut writes = vec![guard];
        if unmetered {
            writes.push(settle_harness_usage(state, round.work_id, report)?);
        }
        Ok((writes, applicable))
    }
}

#[async_trait::async_trait]
impl Rounds for WorkRuntime {
    fn meter(&self, round: WorkBinding, budget: &WorkBudget) -> anyhow::Result<RoundMeter> {
        let mut usage = self.store.usage(round.work_id)?;
        let settled = Spend { calls: Some(usage.model_calls), tokens: Some(usage.total_tokens) };
        // The asking run's active segment stays open until its final fence.
        usage.open_segments = usage.open_segments.saturating_sub(1);
        Ok(RoundMeter { settled, in_flight: usage.unsettled_calls > 0, exhausted: usage.blocked(budget).is_some() })
    }

    fn reopen(self: Arc<Self>, attempt: &AttemptRecord) -> anyhow::Result<Arc<dyn RoundOwner>> {
        let binding = attempt
            .work
            .ok_or_else(|| anyhow::anyhow!("not a Work attempt"))?;
        let input = RunEngine::new(self.runtime.clone()).reserved_input(&attempt.key.run_id)?;
        let spec = self.store.spec(binding.work_id, input.spec_revision)?;
        Ok(Arc::new(super::harness::WorkReview::new(
            self.clone(),
            &spec.definition,
            None,
            input,
        )))
    }

    async fn reconcile(&self, ledger: &AttemptLedger, attempt: &AttemptRecord) -> anyhow::Result<()> {
        self.reconcile_attempt(ledger, attempt).await.map(drop)
    }
}

impl WorkRuntime {
    /// Records that `id` needs recovery for `reason`, unless it already does or
    /// has an outcome.
    pub(super) fn require_recovery(&self, id: WorkId, reason: RecoveryReason) -> WorkResult<()> {
        for _ in 0..8 {
            let state = self.store.work(id)?;
            if state.outcome.is_some() || state.recovery.contains(&reason) {
                return Ok(());
            }
            match self.internal(
                id,
                state.revision,
                operation(&format!("recovery/{id}/{}/{reason:?}", state.revision)),
                InternalAction::RequireRecovery { reason },
            ) {
                Err(WorkError::RevisionConflict { .. }) => continue,
                result => return result.map(|_| ()),
            }
        }
        Err(WorkError::Busy)
    }

    /// A reconciliation command can arrive long after the original slot
    /// disappeared. The same Work settlement validates the pinned proposal,
    /// binding and delivered inputs for both live and recovered attempts.
    /// Returns whether the attempt's round took its outcome; when a later
    /// revision or round already consumed it, the projection is only
    /// acknowledged. The caller ends the attempt's turn.
    pub(crate) async fn reconcile_attempt(
        &self,
        ledger: &AttemptLedger,
        attempt: &AttemptRecord,
    ) -> anyhow::Result<bool> {
        let current = ledger
            .current(&attempt.key.run_id)?
            .ok_or_else(|| anyhow::anyhow!("attempt missing"))?;
        anyhow::ensure!(
            current.key == attempt.key && current.phase == attempt.phase,
            "stale_fence"
        );
        let binding = current
            .work
            .ok_or_else(|| anyhow::anyhow!("not a Work attempt"))?;
        let scoped = self.store.work(binding.work_id)?;
        if scoped.active_run.as_deref() != Some(&attempt.key.run_id) {
            // A later revision or round has already consumed the old outcome.
            ledger.ack_projection(&current.key)?;
            return Ok(false);
        }
        let status = match current.phase {
            AttemptPhase::Settled => RunStatus::Completed,
            AttemptPhase::Cancelled => RunStatus::Cancelled,
            AttemptPhase::Failed => RunStatus::Failed,
            AttemptPhase::Interrupted => RunStatus::Interrupted,
            _ => anyhow::bail!("attempt is not settled"),
        };
        RunEngine::new(self.runtime.clone())
            .project_harness_outcome(
                &current.key.run_id,
                status,
                current.updated_at_ms.max(0) as u64,
                current
                    .report
                    .as_ref()
                    .and_then(|r| r.error.as_deref()),
            )
            .await?;
        self.settle_round(ledger, binding.work_id)?;
        Ok(true)
    }

    /// Ends the active round of `id` from its attempt's outcome, the run record
    /// and the round's tool receipts. A call with no result, or whose effect
    /// is unknown, leaves the Work needing recovery for unknown effects,
    /// unless it is a Work graph call whose graph tells how it ended
    /// (`graph_call_end`). A round whose attempt is undecided, or whose run
    /// still runs, stays active.
    pub(crate) fn settle_round(&self, ledger: &AttemptLedger, id: WorkId) -> anyhow::Result<()> {
        let runs = RunEngine::new(self.runtime.clone());
        for _ in 0..8 {
            let work = self.store.work(id)?;
            let Some(run_id) = work.active_run.as_ref() else {
                return Ok(());
            };
            let round: ExecutionRound = self.store.require(&round_key(id, run_id))?;
            if matches!(round.status, RoundStatus::Settled { .. }) {
                anyhow::bail!("settled round is still active");
            }
            let attempt = ledger.current(run_id)?;
            if attempt
                .as_ref()
                .is_some_and(|a| !a.phase.is_terminal() || a.handoff.is_some())
            {
                return Ok(());
            }
            let record = runs.get_run(run_id)?;
            if record
                .as_ref()
                .is_some_and(|r| r.status == RunStatus::Running)
            {
                return Ok(());
            }
            let proposal = attempt
                .as_ref()
                .filter(|a| {
                    a.phase == AttemptPhase::Settled
                        && a.work == Some(round.binding)
                        && a.work_report_applicable == Some(true)
                })
                .and_then(|a| a.report.as_ref())
                .and_then(|r| r.owner_report.as_ref())
                .map(ReportDraft::from_owner_report)
                .transpose()?;
            if let (Some(outcome), Some(_)) = (&attempt, &proposal) {
                if work.spec_revision == round.spec_revision
                    && work.control_revision == round.control_revision
                    && work.pause.is_none()
                    && work.outcome.is_none()
                    && work.recovery.is_empty()
                {
                    match self.replay_harness_report(outcome) {
                        Ok(()) => {}
                        Err(e)
                            if matches!(
                                e.downcast_ref::<WorkError>(),
                                Some(WorkError::RevisionConflict { .. })
                            ) =>
                        {
                            continue
                        }
                        Err(e)
                            if matches!(
                                e.downcast_ref::<WorkError>(),
                                Some(WorkError::SourceUnavailable(_))
                            ) =>
                        {
                            self.require_recovery(id, RecoveryReason::SourceUnavailable)?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            let report = self.store.get::<ReportProposal>(&report_key(id, run_id))?;
            let mut report_succeeded =
                proposal
                    .as_ref()
                    .zip(report.as_ref())
                    .is_some_and(|(proposal, row)| {
                        row.binding == round.binding && row.draft == *proposal
                    });
            // A Work graph call is explained by the graph it drove, when that
            // graph can tell, whatever the turn records of the call.
            let explained = |call: &crate::runtime::context::CallReceipt| -> WorkResult<bool> {
                let Some(attempt) = attempt.as_ref().filter(|_| is_graph_tool(&call.name)) else { return Ok(false) };
                Ok(self.graph_call_end(&round, &call.id, &attempt.key)?.is_some())
            };
            let mut unknown = false;
            for call in self.round_receipts(&round)? {
                unknown |= call.outcome.is_none_or(|o| o == ToolOutcome::EffectUnknown) && !explained(&call)?;
                if call.outcome == Some(ToolOutcome::Succeeded)
                    && (matches!(call.name.as_str(), "work_report" | "work_request_input")
                        || is_graph_tool(&call.name))
                {
                    if let Some(report) = &report {
                        report_succeeded |= self.context.matches_receipt(
                            &format!("tool/{run_id}/{}/body", call.id),
                            &report.draft.report,
                        )?;
                    }
                }
            }
            if unknown
                && work.outcome.is_none()
                && !work.recovery.contains(&RecoveryReason::UnknownEffects)
            {
                self.require_recovery(id, RecoveryReason::UnknownEffects)?;
                continue;
            }
            let outcome = match record.as_ref().map(|r| r.status) {
                Some(RunStatus::Interrupted) if !unknown && report_succeeded => {
                    RoundOutcome::Succeeded
                }
                // Cancellation commits the business outcome before the last effect settles.
                // Close its active round and retain uncertainty without trying to resume it.
                _ if unknown && work.outcome.is_some() => RoundOutcome::EffectUnknown,
                Some(RunStatus::Completed)
                    if !unknown && (report.is_none() || report_succeeded) =>
                {
                    RoundOutcome::Succeeded
                }
                Some(RunStatus::Completed) => RoundOutcome::Interrupted,
                Some(RunStatus::Failed) => RoundOutcome::Failed,
                _ => RoundOutcome::Interrupted,
            };
            match self.internal(
                id,
                work.revision,
                operation(&format!("settle/{run_id}/{}", work.revision)),
                InternalAction::FinishRound {
                    binding: round.binding,
                    run_id: run_id.clone(),
                    outcome,
                },
            ) {
                Err(WorkError::RevisionConflict { .. }) => continue,
                result => {
                    result?;
                    if let Some(attempt) = &attempt {
                        ledger.ack_projection(&attempt.key)?;
                    }
                    self.wake.notify_one();
                    return Ok(());
                }
            }
        }
        Err(WorkError::Busy.into())
    }

    /// Startup, once graph recovery ran and before the rounds are settled
    /// from their attempts (`WorkDriver::recover`): reconciles from their
    /// graphs the round attempts the last process left awaiting
    /// reconciliation only for the Work graph calls they were making
    /// (`settle_graph_calls`). Returns the Works whose round attempts it
    /// reconciled; each round then settles as any reconciled one does. An
    /// attempt this fails to settle waits for its owner as before: the
    /// error is logged and the start goes on.
    pub(crate) async fn settle_graph_calls_at_restart(
        &self,
        ledger: &AttemptLedger,
        context: &ContextCoordinator,
    ) -> anyhow::Result<Vec<WorkId>> {
        let mut settled = Vec::new();
        for attempt in ledger.awaiting_reconciliation()? {
            let Some(binding) = attempt.work else { continue };
            match self.settle_graph_calls(ledger, context, &attempt).await {
                Ok(true) => settled.push(binding.work_id),
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    attempt_id = %attempt.key.attempt_id,
                    %error,
                    "a round cut off in its Work graph calls still awaits reconciliation"
                ),
            }
        }
        Ok(settled)
    }

    /// Reconciles the round attempt `attempt`, which a restart cut off, by
    /// `recovery` from the graphs its Work graph calls drove, when they
    /// account for every action it awaits (`graph_calls_awaited`); an
    /// attempt of a round its Work no longer runs, or that ran outside the
    /// daemon, is left to its owner. A graph's leaf whose effect is in doubt
    /// is the graph's question, so the attempt records that effect as
    /// unknown rather than reconciled. The first graph that waits for its
    /// owner's decision has it posted as the round's question, as the call
    /// would have when it returned (none once the Work has an outcome); any
    /// other that waits is resumed by a later round, as any graph not ended
    /// is. Each call's end goes into the round's turn, what its graph
    /// returns or no effect for one that made no graph, and the attempt
    /// ends Interrupted. Returns whether it reconciled the attempt.
    async fn settle_graph_calls(
        &self,
        ledger: &AttemptLedger,
        context: &ContextCoordinator,
        attempt: &AttemptRecord,
    ) -> anyhow::Result<bool> {
        let Some(binding) = attempt.work else { return Ok(false) };
        if attempt.handoff.is_some() || !attempt.scope.restart.in_process {
            return Ok(false);
        }
        let work = self.store.work(binding.work_id)?;
        if work.active_run.as_deref() != Some(attempt.key.run_id.as_str()) {
            return Ok(false);
        }
        let round: ExecutionRound = self.store.require(&round_key(binding.work_id, &attempt.key.run_id))?;
        if round.binding != binding {
            return Ok(false);
        }
        let Some(calls) = self.graph_calls_awaited(&round, attempt)? else { return Ok(false) };
        let mut lines = Vec::new();
        for (_, end) in &calls {
            let (GraphCallEnd::Drove { graph, .. }, Some(leaf)) = (end, end.leaves().and_then(|l| l.in_doubt.as_ref())) else {
                continue;
            };
            if attempt.pending_actions.contains(leaf) {
                ledger.record_tool_receipt(&attempt.key, leaf, ToolOutcome::EffectUnknown, None)?;
            }
            lines.push(format!("{leaf}: its doubt is graph {}'s question", graph.run_id));
        }
        let input = RunEngine::new(self.runtime.clone()).reserved_input(&attempt.key.run_id)?;
        let mut may_ask = work.outcome.is_none();
        let mut results = HashMap::new();
        for (call, end) in &calls {
            let (result, line) = match end {
                GraphCallEnd::NoGraph => (
                    CallResult {
                        outcome: ToolOutcome::FailedNoEffect,
                        result: serde_json::Value::Null.to_string(),
                        error: Some("the daemon restarted before the call made its graph, so it had no effect".into()),
                    },
                    format!("{call}: made no graph"),
                ),
                GraphCallEnd::Drove { graph, settlement } => {
                    let asks = matches!(settlement, WorkCallSettlement::Asks(..));
                    let returned = if asks && may_ask {
                        may_ask = false;
                        self.graph_call_result(&input, call, graph)?
                    } else {
                        child_result(graph)
                    };
                    let status = serde_json::to_value(graph.status)?;
                    let waits = if asks { ", waiting for its owner's decision" } else { "" };
                    (
                        CallResult { outcome: ToolOutcome::Succeeded, result: returned.to_string(), error: None },
                        format!("{call}: graph {} is {}{waits}", graph.run_id, status.as_str().unwrap_or("?")),
                    )
                }
            };
            results.insert(call.clone(), result);
            lines.push(line);
        }
        // The leaves whose doubt went to their graph's question are no
        // longer awaited.
        let attempt = ledger
            .current(&attempt.key.run_id)?
            .filter(|current| current.key == attempt.key)
            .ok_or_else(|| anyhow::anyhow!("the round's attempt was taken over"))?;
        let ends = attempt
            .pending_actions
            .iter()
            .map(|action| ActionEnd { action: action.clone(), call: results.remove(action) })
            .collect();
        let evidence = format!("its Work graph calls ended as their graphs tell after a restart: {}", lines.join("; "));
        let command = ledger.reconcile_from_ends(context, &attempt, ends, evidence, "recovery").await?;
        Ok(ledger.control(&attempt.key, &command)?.status == ControlStatus::Accepted)
    }

    /// The Work graph calls the round attempt `attempt` awaits, each with
    /// how it ended as its graph tells (`graph_call_end`), when they account
    /// for every action it awaits: at least one action is such a call of
    /// the round's turn, every action that is a call of the turn is one,
    /// and every other is a tool leaf one of their graphs carries. None
    /// otherwise, and while any of those graphs cannot tell. A call's
    /// result in the turn does not matter: one written before a cut (the
    /// live call writes it before the attempt's receipt) is kept.
    fn graph_calls_awaited(
        &self,
        round: &ExecutionRound,
        attempt: &AttemptRecord,
    ) -> WorkResult<Option<Vec<(String, GraphCallEnd)>>> {
        let turn: HashMap<String, String> =
            self.round_receipts(round)?.into_iter().map(|call| (call.id, call.name)).collect();
        let mut calls = Vec::new();
        let mut rest = Vec::new();
        for action in &attempt.pending_actions {
            match turn.get(action) {
                Some(name) if is_graph_tool(name) => {
                    let Some(end) = self.graph_call_end(round, action, &attempt.key)? else { return Ok(None) };
                    calls.push((action.clone(), end));
                }
                Some(_) => return Ok(None),
                None => rest.push(action),
            }
        }
        let carried = |action: &String| {
            calls.iter().any(|(_, end)| end.leaves().is_some_and(|leaves| leaves.actions.contains(action)))
        };
        Ok((!calls.is_empty() && rest.into_iter().all(carried)).then_some(calls))
    }
}
