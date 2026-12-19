//! A Work round runs as a harness attempt. This module is Work's side of the
//! harness round ports: the guards the ledger commits with a round's attempt,
//! and the round's settlement from its attempt's outcome, for a slot that just
//! ended, at startup and when a reconciliation decides the attempt.
use super::{
    context::operation,
    model::{ExecutionRound, ReportProposal, RoundStatus},
    store::{harness_dispatch_guard, harness_result_guard, report_key, round_key},
    usage::{reserve_harness_usage, settle_harness_usage},
    *,
};
use crate::{
    harness::{
        ledger::{AttemptLedger, AttemptPhase, AttemptRecord, AttemptReport, Spend},
        round::{RoundGuards, RoundMeter, RoundOwner, Rounds},
    },
    runtime::run::{RunEngine, RunStatus},
};
use miumiu_core::{WorkBinding, WorkId};
use mmdb::{NamespacedStateMutation, StateStore};
use std::sync::Arc;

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
    /// and the round's tool receipts. A round whose attempt is undecided, or
    /// whose run still runs, stays active.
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
            let mut unknown = false;
            for call in self.round_receipts(&round)? {
                use crate::tools::types::ToolOutcome;
                unknown |= call.outcome.is_none_or(|o| o == ToolOutcome::EffectUnknown);
                if call.outcome == Some(ToolOutcome::Succeeded)
                    && matches!(
                        call.name.as_str(),
                        "work_report" | "work_request_input" | "work_graph" | "delegate"
                    )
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
}
