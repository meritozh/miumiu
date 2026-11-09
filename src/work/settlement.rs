//! A report is a proposal; only settlement can advance work or publish delivery.
use super::{contracts::*, model::*, transition::*};
use miumiu_core::WorkBinding;

pub(crate) fn finish(
    snapshot: &Snapshot,
    binding: &WorkBinding,
    run_id: &str,
    outcome: RoundOutcome,
    now: u64,
    sources_current: bool,
) -> WorkResult<Change> {
    let mut round = checked_round(snapshot, binding, run_id)?;
    if matches!(round.value.status, RoundStatus::Settled { .. }) {
        return Err(WorkError::Invalid("round is already settled"));
    }
    let mut change = start(snapshot, WorkEventKind::RoundFinished, None, now)?;
    change.run_id = Some(run_id.into());
    change.execution_binding = Some(*binding);
    change.source = snapshot
        .report
        .as_ref()
        .map(|report| report.draft.report.clone());
    let is_current = change.state.binding().as_ref() == Some(binding)
        && change.state.active_run.as_deref() == Some(run_id);
    let mut applied = false;
    if is_current {
        change.state.continuation = None;
        change.state.first_dispatch = None;
        let authorized_continuation =
            change
                .state
                .continue_after_round
                .take()
                .is_some_and(|intent| {
                    intent.run_id == run_id
                        && intent.control_revision == change.state.control_revision
                        && change.state.stop_requested
                        && change.state.pause.is_none()
                        && outcome == RoundOutcome::Interrupted
                });
        change.state.active_run = None;
        change.state.execution_sealed = false;
        change.state.stop_requested = false;
        if outcome == RoundOutcome::EffectUnknown {
            change.state.recovery.insert(RecoveryReason::UnknownEffects);
        }
        if change.state.outcome.is_none() {
            if outcome != RoundOutcome::Succeeded {
                if outcome != RoundOutcome::EffectUnknown
                    && change.state.pause.is_none()
                    && !authorized_continuation
                {
                    change.state.recovery.insert(RecoveryReason::Interrupted);
                }
                change.state.ready = true;
            } else if round.value.spec_revision != change.state.spec_revision {
                // An explicit revision already authorizes a new round. Keep
                // old evidence without consuming inputs against the new spec.
                change.state.ready = true;
            } else if change.state.pause.is_some()
                || !change.state.recovery.is_empty()
                || round.value.control_revision != change.state.control_revision
            {
                change.state.ready = true;
            } else if let Some(report) = &snapshot.report {
                if sources_current {
                    apply_report(snapshot, &mut change, report)?;
                    applied = true;
                } else {
                    change
                        .state
                        .recovery
                        .insert(RecoveryReason::SourceUnavailable);
                    change.state.ready = true;
                }
            } else {
                change.state.recovery.insert(RecoveryReason::MissingReport);
                change.state.ready = true;
            }
        }
    }
    round.value.status = RoundStatus::Settled {
        outcome,
        report_applied: applied,
    };
    change.records.push(RecordChange::Round(round));
    Ok(change)
}

fn apply_report(
    snapshot: &Snapshot,
    change: &mut Change,
    report: &ReportProposal,
) -> WorkResult<()> {
    let proposal = &report.draft;
    change.required_sources.extend(snapshot.spec.sources());
    change.required_sources.extend(report_sources(proposal));
    let mut processed = Vec::new();
    for mut input in snapshot.inputs.clone() {
        if proposal.processed_inputs.contains(&input.value.sequence) {
            if input.value.status != InputStatus::Pending
                || input.value.last_delivered_run.as_deref() != Some(&report.run_id)
            {
                return Err(WorkError::Corrupt(
                    "reported input lacks a current delivery receipt".into(),
                ));
            }
            change.required_sources.insert(input.value.source.clone());
            input.value.status = InputStatus::Processed {
                run_id: report.run_id.clone(),
            };
            change.state.pending_inputs = change
                .state
                .pending_inputs
                .checked_sub(1)
                .ok_or_else(|| WorkError::Corrupt("negative pending input count".into()))?;
            processed.push(input.value.sequence);
            change.records.push(RecordChange::Input(input));
        }
    }
    if processed.len() != proposal.processed_inputs.len() {
        return Err(WorkError::Corrupt(
            "report input manifest is incomplete".into(),
        ));
    }
    let mut evidence = proposal
        .new_sources
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    evidence.extend(proposal.artifacts.iter().map(|a| a.artifact.clone()));
    let new_evidence = evidence
        .difference(&snapshot.seen_evidence)
        .cloned()
        .collect::<Vec<_>>();
    for source in &new_evidence {
        change
            .records
            .push(RecordChange::ProgressEvidence(ProgressEvidence {
                cycle_no: change.state.cycle_no,
                source: source.clone(),
                run_id: report.run_id.clone(),
            }));
    }
    match &proposal.next {
        ReportNext::Continue { next_action } => {
            if change.state.conditional_restart {
                change.state.continuation = Some(Continuation {
                    run_id: report.run_id.clone(),
                    binding: report.binding,
                    spec_revision: change.state.spec_revision,
                    control_revision: change.state.control_revision,
                    next_action: next_action.clone(),
                    recovered: None,
                    child: None,
                });
            }
            let mut sources = proposal.new_sources.clone();
            sources.sort();
            sources.dedup();
            let mut artifacts = proposal
                .artifacts
                .iter()
                .map(|a| &a.artifact)
                .collect::<Vec<_>>();
            artifacts.sort();
            artifacts.dedup();
            processed.sort();
            let fingerprint =
                blake3::hash(&serde_json::to_vec(&(&sources, &artifacts, &processed))?)
                    .to_hex()
                    .to_string();
            if (new_evidence.is_empty() && processed.is_empty())
                || change.state.last_progress.as_ref() == Some(&fingerprint)
            {
                change.state.recovery.insert(RecoveryReason::NoProgress);
            } else {
                change.state.last_progress = Some(fingerprint);
            }
            change.state.ready = true;
        }
        ReportNext::NeedDecision {
            question,
            choices,
            child,
        } => {
            if child.is_none() && change.state.pending_inputs > 0 {
                change.state.ready = true;
            } else {
                change.state.attention_sequence = next(change.state.attention_sequence)?;
                let id = change.state.attention_sequence;
                change.state.attention = Some(id);
                change.state.ready = false;
                change.attention = Some(id);
                change.records.push(RecordChange::Attention(Stored {
                    revision: 0,
                    value: Attention {
                        child: child.clone(),
                        child_answer: None,
                        id,
                        revision: 1,
                        cycle_no: change.state.cycle_no,
                        spec_revision: change.state.spec_revision,
                        question: question.clone(),
                        choices: choices.clone(),
                        status: AttentionStatus::Pending,
                    },
                }));
            }
        }
        ReportNext::Deliver => {
            if change.state.pending_inputs > 0 {
                change.state.ready = true;
            } else {
                change.state.delivery_sequence = next(change.state.delivery_sequence)?;
                let version = change.state.delivery_sequence;
                change.state.current_delivery = Some(version);
                change.state.ready = false;
                change.delivery_version = Some(version);
                change.records.push(RecordChange::Delivery(Delivery {
                    version,
                    cycle_no: change.state.cycle_no,
                    spec_revision: change.state.spec_revision,
                    run_id: report.run_id.clone(),
                    report: proposal.report.clone(),
                    artifacts: proposal.artifacts.clone(),
                    created_at_ms: change.state.updated_at_ms,
                }));
                if snapshot.spec.definition.completion == CompletionPolicy::OnDelivery {
                    complete(
                        change,
                        snapshot.cycle.clone(),
                        version,
                        CompletionPolicy::OnDelivery,
                        None,
                    );
                }
            }
        }
        ReportNext::NeedsRecovery { reason } => {
            change.state.recovery.insert(*reason);
            change.state.ready = true;
        }
    }
    Ok(())
}
