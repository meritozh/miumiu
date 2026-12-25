//! Work-owned control checkpoints. Return the mutations to the work command
//! so its receipt and the graph observation become durable together.
use super::*;
use crate::runtime::graph::journal::GRAPH_STATE_NAMESPACE;

/// The decision the Work graph `run` waits for from its owner: whether to
/// approve its approval step, or whether the effect of its node in doubt
/// happened. None while it waits for neither.
#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
pub(crate) fn pending_decision(run: &GraphRun) -> Option<crate::work::ChildDecision> {
    let s = run.suspension.as_ref()?;
    if !matches!(
        s.reason,
        GraphSuspensionReason::Approval | GraphSuspensionReason::EffectUnknown
    ) {
        return None;
    }
    Some(crate::work::ChildDecision {
        run_id: run.run_id.clone(),
        plan_revision: run.active_plan_revision,
        execution_id: s.execution_id.clone()?,
        reason: s.reason,
    })
}

/// Retire a parked plan when its owning specification or cycle is withdrawn.
/// In-flight attempts keep their receipts and are settled by the active driver
/// or by crash recovery before this function may touch them.
pub(crate) fn retire_parked_work_child(
    store: &GraphStore,
    child: &GraphRun,
) -> anyhow::Result<Vec<mmdb::NamespacedStateMutation>> {
    let stored = store
        .get_run(&child.run_id)?
        .ok_or_else(|| anyhow::anyhow!("missing work child"))?;
    let mut run = stored.value;
    anyhow::ensure!(
        run.work_owner.is_some() && run.work_owner == child.work_owner,
        "child changed owner"
    );
    let parked = matches!(
        run.status,
        GraphRunStatus::Planned | GraphRunStatus::Running
    ) && run.running_node_id.is_none();
    let approval = run
        .suspension
        .as_ref()
        .filter(|s| {
            run.status == GraphRunStatus::Suspended && s.reason == GraphSuspensionReason::Approval
        })
        .and_then(|s| s.execution_id.clone());
    if !parked && approval.is_none() {
        return Ok(Vec::new());
    }
    let now = now_u64();
    run.status = GraphRunStatus::Cancelled;
    run.ready_node_ids.clear();
    run.running_node_id = None;
    run.suspension = None;
    run.updated_at_ts = now;
    run.completed_at_ts = Some(now);
    let events = append_events(
        &mut run,
        vec![EventSpec::run(
            RunEventKind::RunCancelled,
            json!({"reason":"work_authorization_ended"}),
        )],
    )?;
    let run = CasWrite::update(run, stored.revision);
    let mutations = if let Some(id) = approval {
        let mut node = store
            .get_node_execution(&run.value.run_id, &id)?
            .ok_or_else(|| anyhow::anyhow!("missing approval attempt"))?;
        anyhow::ensure!(
            node.value.status == NodeExecutionStatus::Suspended,
            "approval attempt not suspended"
        );
        node.value.status = NodeExecutionStatus::Interrupted;
        node.value.completed_at_ts = Some(now);
        store.checkpoint_mutations(
            &run,
            &CasWrite::update(node.value, node.revision),
            None,
            &events,
        )?
    } else {
        store.run_event_mutations(&run, &events)?
    };
    Ok(mutations
        .into_iter()
        .map(|m| mmdb::NamespacedStateMutation::new(GRAPH_STATE_NAMESPACE, m))
        .collect())
}

/// Prepare a human observation for the same CAS batch as the work command.
/// An observed effect alone cannot supply a missing node result. Close the
/// interrupted attempt and leave any further execution to an explicit round.
/// The observation settles the attempt's effect receipt, when it has one.
pub(crate) fn reconcile_work_child(
    store: &GraphStore,
    work: miumiu_core::WorkId,
    cycle: u64,
    decision: &crate::work::ChildDecision,
    observation: &crate::work::ChildEffectObservation,
    source: &mmdb::context::RecordPin,
) -> anyhow::Result<Vec<mmdb::NamespacedStateMutation>> {
    use crate::work::ChildEffectObservation;
    let stored = store
        .get_run(&decision.run_id)?
        .ok_or_else(|| anyhow::anyhow!("unknown graph"))?;
    let mut run = stored.value;
    let owner = run
        .work_owner
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("standalone graph"))?;
    anyhow::ensure!(
        owner.binding.work_id == work
            && owner.binding.cycle_no == cycle
            && run.active_plan_revision == decision.plan_revision
            && run.status == GraphRunStatus::EffectUnknown,
        "stale work graph"
    );
    let suspension = run
        .suspension
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing suspension"))?;
    anyhow::ensure!(
        suspension.reason == GraphSuspensionReason::EffectUnknown
            && decision.reason == suspension.reason
            && suspension.execution_id.as_ref() == Some(&decision.execution_id),
        "stale attempt"
    );
    let mut node = store
        .get_node_execution(&run.run_id, &decision.execution_id)?
        .ok_or_else(|| anyhow::anyhow!("missing attempt"))?;
    anyhow::ensure!(
        node.value.status == NodeExecutionStatus::EffectUnknown,
        "invalid attempt status"
    );
    let now = now_u64();
    // A write keeps a receipt under its effect key. A read node keeps none,
    // though it can be in doubt: an agent node held to plan may declare that
    // it only reads, and its child call may still have completed an effect,
    // which the child's own ledger holds. Then there is nothing to settle.
    let mut receipt = match node.value.effect_key.as_deref() {
        Some(key) => Some(
            store
                .get_effect(&run.run_id, key)?
                .ok_or_else(|| anyhow::anyhow!("missing effect receipt"))?,
        ),
        None => {
            anyhow::ensure!(!node.value.effect_class.is_write(), "missing effect key");
            None
        }
    };
    if let Some(receipt) = receipt.as_mut() {
        anyhow::ensure!(
            receipt.value.status == EffectReceiptStatus::Unknown,
            "effect already settled"
        );
        receipt.value.status = match observation {
            ChildEffectObservation::Occurred => EffectReceiptStatus::Committed,
            ChildEffectObservation::Absent => EffectReceiptStatus::NotCommitted,
            ChildEffectObservation::Partial => EffectReceiptStatus::PartiallyCommitted,
        };
        receipt.value.external_receipt_id = Some(source.record.id.to_string());
        receipt.value.committed_at_ts =
            matches!(observation, ChildEffectObservation::Occurred).then_some(now);
    }
    node.value.status = NodeExecutionStatus::Interrupted;
    node.value.error_code = Some("operator_reconciled".into());
    node.value.completed_at_ts = Some(now);
    run.status = GraphRunStatus::Failed;
    run.error = Some("Interrupted attempt reconciled by operator; no verified node output".into());
    run.suspension = None;
    run.running_node_id = None;
    run.ready_node_ids.clear();
    run.updated_at_ts = now;
    run.completed_at_ts = Some(now);
    let events = append_events(
        &mut run,
        vec![
            EventSpec::node(
                RunEventKind::EffectResolved,
                &decision.execution_id,
                json!({"observation":observation,"source":source}),
            ),
            EventSpec::run(
                RunEventKind::RunFailed,
                json!({"reason":"interrupted_attempt_reconciled"}),
            ),
        ],
    )?;
    let mutations = store.checkpoint_mutations(
        &CasWrite::update(run, stored.revision),
        &CasWrite::update(node.value, node.revision),
        receipt
            .map(|receipt| CasWrite::update(receipt.value, receipt.revision))
            .as_ref(),
        &events,
    )?;
    Ok(mutations
        .into_iter()
        .map(|m| mmdb::NamespacedStateMutation::new(GRAPH_STATE_NAMESPACE, m))
        .collect())
}
