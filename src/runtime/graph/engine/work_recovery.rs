//! What a Work-owned graph tells its Work after the fact, and the Work's
//! control checkpoints on it. The checkpoints return their mutations to the
//! work command so its receipt and the graph observation become durable
//! together.
use super::*;
use std::collections::BTreeSet;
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

/// What a Work graph tells, after a restart, of the call of a round attempt
/// that drove it (`GraphStore::work_call_settlement`): the graph is the
/// record of that call's effects.
#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WorkCallSettlement {
    /// Nothing the graph did is in doubt and it waits for no decision of
    /// its owner: the call drove it to where it stands.
    Settled(CarriedLeaves),
    /// The graph waits for its owner's decision, and whatever of it is in
    /// doubt is that question.
    Asks(crate::work::ChildDecision, CarriedLeaves),
    /// A node of the graph may still run, or something it did is in doubt
    /// beyond its question: only the owner can tell.
    CannotTell,
}

/// The actions of a Work graph's tool leaves (`leaf_action`) that the round
/// attempt driving the graph may still await: how each ended is the
/// graph's, as its node ended.
#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CarriedLeaves {
    pub(crate) actions: BTreeSet<String>,
    /// The one of them whose effect is in doubt: the graph's question.
    pub(crate) in_doubt: Option<String>,
}

impl GraphStore {
    /// What the Work graph `run` tells, after a restart, of the call of the
    /// round attempt `attempt` that drove it. It cannot tell while a node
    /// of it runs, other than one parked at its suspension (a start that
    /// does not recover graphs leaves one running),
    /// while it replans, or while anything it did is in doubt beyond its
    /// question: a node execution in doubt, or an effect receipt prepared
    /// or unknown, that is not its suspended node's. Otherwise it asks
    /// while it waits for its owner's decision (`pending_decision`), and
    /// the call is settled. The leaves it carries are its tool leaves' when
    /// `attempt` drives it (a node's start records the attempt), none
    /// otherwise.
    #[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
    pub(crate) fn work_call_settlement(
        &self,
        run: &GraphRun,
        attempt: &miumiu_contracts::harness::AttemptKey,
    ) -> anyhow::Result<WorkCallSettlement> {
        let executions: Vec<NodeExecution> = self
            .list_node_executions(&run.run_id)?
            .into_iter()
            .map(|stored| stored.value)
            .collect();
        let question = run
            .suspension
            .as_ref()
            .filter(|s| s.reason == GraphSuspensionReason::EffectUnknown)
            .and_then(|s| s.execution_id.as_deref())
            .and_then(|id| executions.iter().find(|e| e.execution_id == id));
        let asked = |execution: &str| question.is_some_and(|q| q.execution_id == execution);
        // A node parked at the graph's suspension (an approval step) does not run.
        let parked = |node: &str| run.suspension.as_ref().is_some_and(|s| s.node_id == node);
        let running = run.running_node_id.as_deref().is_some_and(|node| !parked(node))
            || run.status == GraphRunStatus::Replanning
            || executions.iter().any(|e| e.status == NodeExecutionStatus::Running);
        let in_doubt = executions
            .iter()
            .any(|e| e.status == NodeExecutionStatus::EffectUnknown && !asked(&e.execution_id));
        let asked_effect = question.and_then(|q| q.effect_key.as_deref());
        let open_effect = self.list_effects(&run.run_id)?.into_iter().any(|r| {
            matches!(r.value.status, EffectReceiptStatus::Prepared | EffectReceiptStatus::Unknown)
                && asked_effect != Some(r.value.effect_key.as_str())
        });
        if running || in_doubt || open_effect {
            return Ok(WorkCallSettlement::CannotTell);
        }
        let mut leaves = CarriedLeaves::default();
        if run.work_owner.as_ref().is_some_and(|owner| owner.round.attempt == *attempt) {
            let mut plans = HashMap::new();
            for execution in &executions {
                let plan = match plans.entry(execution.plan_revision) {
                    std::collections::hash_map::Entry::Occupied(plan) => plan.into_mut(),
                    std::collections::hash_map::Entry::Vacant(slot) => slot.insert(
                        self.get_plan(&run.run_id, execution.plan_revision)?
                            .ok_or_else(|| anyhow::anyhow!("plan {} of graph {} is missing", execution.plan_revision, run.run_id))?
                            .value,
                    ),
                };
                if matches!(graph_node(&plan.graph, &execution.node_id)?.kind, NodeKind::Tool { .. }) {
                    leaves.actions.insert(leaf_action(&execution.execution_id));
                }
            }
            leaves.in_doubt = question
                .map(|q| leaf_action(&q.execution_id))
                .filter(|action| leaves.actions.contains(action));
        }
        Ok(match pending_decision(run) {
            Some(decision) => WorkCallSettlement::Asks(decision, leaves),
            None => WorkCallSettlement::Settled(leaves),
        })
    }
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
