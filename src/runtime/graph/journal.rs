use std::sync::Arc;

use anyhow::{Context, Result};
use mmdb::StateMutation;
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::model::{
    EffectReceipt, GraphRun, NodeExecution, PlanRevision, RunEvent,
};
use crate::runtime::store::RuntimeStore;

pub const GRAPH_STATE_NAMESPACE: &str = "runtime.graph_v1";

/// A persisted value together with mmdb StateStore's compare-and-swap revision.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored<T> {
    pub value: T,
    pub revision: u64,
}

/// A value to write and the StateStore revision it is expected to replace (0 = create).
#[derive(Debug, Clone, PartialEq)]
pub struct CasWrite<T> {
    pub value: T,
    pub expected_revision: u64,
}

impl<T> CasWrite<T> {
    pub fn create(value: T) -> Self {
        Self {
            value,
            expected_revision: 0,
        }
    }

    pub fn update(value: T, expected_revision: u64) -> Self {
        Self {
            value,
            expected_revision,
        }
    }
}

/// Durable persistence and work-child coordination for execution graphs.
#[derive(Clone)]
pub struct GraphStore {
    runtime: Arc<RuntimeStore>,
}

impl GraphStore {
    pub fn new(runtime: Arc<RuntimeStore>) -> Self {
        Self { runtime }
    }

    pub(crate) fn belongs_to(&self, runtime: &Arc<RuntimeStore>) -> bool {
        Arc::ptr_eq(&self.runtime, runtime)
    }

    #[cfg(test)]
    pub(crate) fn runtime(&self) -> &Arc<RuntimeStore> {
        &self.runtime
    }

    pub(crate) fn insert_run(
        &self,
        run: GraphRun,
        plan: PlanRevision,
        event: RunEvent,
    ) -> Result<Stored<GraphRun>> {
        anyhow::ensure!(run.work_owner.is_some(), "expected a work-owned graph");
        let writes = self
            .initial_batch(&run, &plan, &event)?
            .into_iter()
            .map(|m| mmdb::NamespacedStateMutation::new(GRAPH_STATE_NAMESPACE, m))
            .collect::<Vec<_>>();
        self.runtime.state().apply_namespaced(writes)?;
        Ok(Stored {
            value: run,
            revision: 1,
        })
    }

    pub fn create_run(
        &self,
        run: GraphRun,
        plan: PlanRevision,
        event: RunEvent,
    ) -> Result<Stored<GraphRun>> {
        anyhow::ensure!(
            run.work_owner.is_none(),
            "work graph creation requires a live lease"
        );
        let mutations = self.initial_batch(&run, &plan, &event)?;
        self.apply(mutations, "create graph run")?;
        Ok(Stored {
            value: run,
            revision: 1,
        })
    }

    pub fn initial_batch(
        &self,
        run: &GraphRun,
        plan: &PlanRevision,
        event: &RunEvent,
    ) -> Result<Vec<StateMutation>> {
        anyhow::ensure!(!run.run_id.is_empty(), "run_id must not be empty");
        anyhow::ensure!(!run.session_id.is_empty(), "session_id must not be empty");
        anyhow::ensure!(plan.run_id == run.run_id, "initial plan run_id mismatch");
        anyhow::ensure!(event.run_id == run.run_id, "initial event run_id mismatch");
        let mut mutations = vec![
            put_mutation(run_key(&run.run_id), &run, 0)?,
            put_mutation(plan_key(&plan.run_id, plan.revision), &plan, 0)?,
            put_mutation(event_key(&event.run_id, event.sequence), &event, 0)?,
        ];
        if let Some(owner) = &run.work_owner {
            mutations.push(put_mutation(work_child_key(owner, &run.run_id), &run.run_id, 0)?);
        }
        Ok(mutations)
    }

    pub fn commit_checkpoint(
        &self,
        run: CasWrite<GraphRun>,
        node: CasWrite<NodeExecution>,
        effect: Option<CasWrite<EffectReceipt>>,
        events: Vec<RunEvent>,
    ) -> Result<Stored<GraphRun>> {
        let mutations = self.checkpoint_mutations(&run, &node, effect.as_ref(), &events)?;
        self.apply(mutations, "commit graph checkpoint")?;
        Ok(Stored {
            value: run.value,
            revision: run.expected_revision.saturating_add(1),
        })
    }

    pub fn checkpoint_mutations(
        &self,
        run: &CasWrite<GraphRun>,
        node: &CasWrite<NodeExecution>,
        effect: Option<&CasWrite<EffectReceipt>>,
        events: &[RunEvent],
    ) -> Result<Vec<StateMutation>> {
        let mut mutations = self.run_event_mutations(run, events)?;
        mutations.push(put_mutation(
            hex_key("node", &node.value.run_id, &node.value.execution_id),
            &node.value,
            node.expected_revision,
        )?);
        if let Some(effect) = effect {
            mutations.push(put_mutation(
                hex_key("effect", &effect.value.run_id, &effect.value.effect_key),
                &effect.value,
                effect.expected_revision,
            )?);
        }
        Ok(mutations)
    }

    pub fn commit_run_events(
        &self,
        run: CasWrite<GraphRun>,
        events: Vec<RunEvent>,
    ) -> Result<Stored<GraphRun>> {
        let mutations = self.run_event_mutations(&run, &events)?;
        self.apply(mutations, "commit graph run events")?;
        Ok(Stored {
            value: run.value,
            revision: run.expected_revision.saturating_add(1),
        })
    }

    pub fn run_event_mutations(
        &self,
        run: &CasWrite<GraphRun>,
        events: &[RunEvent],
    ) -> Result<Vec<StateMutation>> {
        anyhow::ensure!(
            run.expected_revision > 0,
            "transition must update an existing graph run"
        );
        anyhow::ensure!(
            !events.is_empty(),
            "graph transition must append at least one run event"
        );
        let mut mutations = vec![put_mutation(
            run_key(&run.value.run_id),
            &run.value,
            run.expected_revision,
        )?];
        for event in events {
            mutations.push(put_mutation(
                event_key(&event.run_id, event.sequence),
                event,
                0,
            )?);
        }
        Ok(mutations)
    }

    pub fn create_plan_and_activate(
        &self,
        run: CasWrite<GraphRun>,
        plan: PlanRevision,
        events: Vec<RunEvent>,
    ) -> Result<Stored<GraphRun>> {
        anyhow::ensure!(
            plan.run_id == run.value.run_id && run.value.active_plan_revision == plan.revision,
            "plan revision does not match graph run"
        );
        let mut mutations = self.run_event_mutations(&run, &events)?;
        mutations.push(put_mutation(
            plan_key(&plan.run_id, plan.revision),
            &plan,
            0,
        )?);
        self.apply(mutations, "create and activate graph plan revision")?;
        Ok(Stored {
            value: run.value,
            revision: run.expected_revision.saturating_add(1),
        })
    }

    pub fn work_children(&self, work: miumiu_core::WorkId, cycle: u64) -> Result<Vec<GraphRun>> {
        let prefix = format!("work-child/{work}/{cycle}/");
        let ids = self.scan::<String>(prefix.as_bytes(), 129, "list work child graphs")?;
        ids.into_iter()
            .map(|id| {
                self.get_run(&id.value)?
                    .map(|row| row.value)
                    .ok_or_else(|| anyhow::anyhow!("missing indexed work child"))
            })
            .collect()
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<Stored<GraphRun>>> {
        self.get(&run_key(run_id), "read graph run")
    }

    pub fn list_runs(&self, limit: usize) -> Result<Vec<Stored<GraphRun>>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut runs = self.scan::<GraphRun>(b"run/", usize::MAX, "list graph runs")?;
        runs.sort_by(|left, right| {
            right
                .value
                .updated_at_ts
                .cmp(&left.value.updated_at_ts)
                .then_with(|| left.value.run_id.cmp(&right.value.run_id))
        });
        runs.truncate(limit);
        Ok(runs)
    }

    /// Graph runs stopped at an approval node, waiting for an answer.
    pub(crate) fn awaiting_approval(&self) -> Result<Vec<GraphRun>> {
        Ok(self
            .scan::<GraphRun>(b"run/", usize::MAX, "list graph runs")?
            .into_iter()
            .map(|run| run.value)
            .filter(|run| run.awaits_approval())
            .collect())
    }

    /// Graph runs of a session that have not ended.
    pub(crate) fn unfinished_runs(&self, session: &str) -> Result<Vec<GraphRun>> {
        Ok(self
            .scan::<GraphRun>(b"run/", usize::MAX, "list graph runs")?
            .into_iter()
            .map(|run| run.value)
            .filter(|run| run.session_id == session && !run.status.is_terminal())
            .collect())
    }

    /// Drops the ended graph runs of a purged session, with their plans,
    /// node executions, events and effect receipts: they hold what the
    /// session's agents produced. Unfinished runs stay (a purge waits for them).
    pub(crate) fn forget_session(&self, session: &str) -> Result<()> {
        let state = self.runtime.state();
        for run in self.scan::<GraphRun>(b"run/", usize::MAX, "list graph runs")? {
            let run = run.value;
            if run.session_id != session || !run.status.is_terminal() {
                continue;
            }
            for kind in ["plan", "node", "event", "effect"] {
                state
                    .replace_prefix(GRAPH_STATE_NAMESPACE, scope_prefix(kind, &run.run_id, ""), Vec::new())
                    .context("forget graph run records")?;
            }
            self.apply(vec![StateMutation::Delete { key: run_key(&run.run_id), expected_revision: None }], "forget graph run")?;
        }
        Ok(())
    }

    pub fn get_plan(&self, run_id: &str, revision: u32) -> Result<Option<Stored<PlanRevision>>> {
        self.get(&plan_key(run_id, revision), "read graph plan revision")
    }

    #[cfg(test)]
    pub fn list_plans(&self, run_id: &str) -> Result<Vec<Stored<PlanRevision>>> {
        self.scan(
            &scope_prefix("plan", run_id, ""),
            usize::MAX,
            "list graph plan revisions",
        )
    }

    pub fn get_node_execution(
        &self,
        run_id: &str,
        execution_id: &str,
    ) -> Result<Option<Stored<NodeExecution>>> {
        self.get(&hex_key("node", run_id, execution_id), "read graph node execution")
    }

    pub fn list_node_executions(&self, run_id: &str) -> Result<Vec<Stored<NodeExecution>>> {
        let mut nodes = self.scan(
            &scope_prefix("node", run_id, ""),
            usize::MAX,
            "list graph node executions",
        )?;
        nodes.sort_by(|left: &Stored<NodeExecution>, right| {
            left.value
                .started_at_ts
                .cmp(&right.value.started_at_ts)
                .then_with(|| left.value.execution_id.cmp(&right.value.execution_id))
        });
        Ok(nodes)
    }

    /// Return events strictly after `after_sequence`, ordered by sequence.
    pub fn list_events(
        &self,
        run_id: &str,
        after_sequence: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Stored<RunEvent>>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut events = self.scan::<RunEvent>(
            &scope_prefix("event", run_id, ""),
            usize::MAX,
            "list graph run events",
        )?;
        if let Some(after) = after_sequence {
            events.retain(|event| event.value.sequence > after);
        }
        events.truncate(limit);
        Ok(events)
    }

    pub fn get_effect(
        &self,
        run_id: &str,
        receipt_key: &str,
    ) -> Result<Option<Stored<EffectReceipt>>> {
        self.get(
            &hex_key("effect", run_id, receipt_key),
            "read graph effect receipt",
        )
    }

    pub fn list_effects(&self, run_id: &str) -> Result<Vec<Stored<EffectReceipt>>> {
        let mut effects = self.scan(
            &scope_prefix("effect", run_id, ""),
            usize::MAX,
            "list graph effect receipts",
        )?;
        effects.sort_by(|left: &Stored<EffectReceipt>, right| {
            left.value
                .prepared_at_ts
                .cmp(&right.value.prepared_at_ts)
                .then_with(|| left.value.effect_key.cmp(&right.value.effect_key))
        });
        Ok(effects)
    }

    fn get<T: DeserializeOwned>(&self, key: &[u8], operation: &str) -> Result<Option<Stored<T>>> {
        self.runtime
            .state()
            .get(GRAPH_STATE_NAMESPACE, key)
            .with_context(|| operation.to_string())?
            .map(|entry| {
                Ok(Stored {
                    value: serde_json::from_value(entry.value)
                        .with_context(|| format!("{operation}: decode persisted value"))?,
                    revision: entry.revision,
                })
            })
            .transpose()
    }

    fn scan<T: DeserializeOwned>(
        &self,
        prefix: &[u8],
        limit: usize,
        operation: &str,
    ) -> Result<Vec<Stored<T>>> {
        self.runtime
            .state()
            .scan_prefix(GRAPH_STATE_NAMESPACE, prefix, limit)
            .with_context(|| operation.to_string())?
            .into_iter()
            .map(|entry| {
                Ok(Stored {
                    value: serde_json::from_value(entry.value)
                        .with_context(|| format!("{operation}: decode persisted value"))?,
                    revision: entry.revision,
                })
            })
            .collect()
    }

    fn apply(&self, mutations: Vec<StateMutation>, operation: &str) -> Result<()> {
        self.runtime
            .state()
            .apply(GRAPH_STATE_NAMESPACE, mutations)
            .map_err(|error| anyhow::anyhow!("{operation}: {error}"))
    }
}

fn work_child_key(owner: &super::model::WorkGraphOwner, run: &str) -> Vec<u8> {
    format!("work-child/{}/{}/{}", owner.binding.work_id, owner.binding.cycle_no, run).into_bytes()
}

fn put_mutation<T: Serialize>(
    key: Vec<u8>,
    value: &T,
    expected_revision: u64,
) -> Result<StateMutation> {
    Ok(StateMutation::Put {
        key,
        value: serde_json::to_value(value).context("encode graph state value")?,
        expected_revision: Some(expected_revision),
    })
}

fn run_key(run_id: &str) -> Vec<u8> {
    format!("run/{}", encode_segment(run_id)).into_bytes()
}

fn scope_prefix(kind: &str, scope: &str, tail: &str) -> Vec<u8> {
    format!("{kind}/{}/{tail}", encode_segment(scope)).into_bytes()
}

fn hex_key(kind: &str, run_id: &str, item: &str) -> Vec<u8> {
    let mut key = scope_prefix(kind, run_id, "");
    key.extend_from_slice(encode_segment(item).as_bytes());
    key
}

fn plan_key(run_id: &str, revision: u32) -> Vec<u8> {
    let mut key = scope_prefix("plan", run_id, "");
    key.extend_from_slice(format!("{revision:010}").as_bytes());
    key
}

fn event_key(run_id: &str, sequence: u64) -> Vec<u8> {
    let mut key = scope_prefix("event", run_id, "");
    key.extend_from_slice(format!("{sequence:020}").as_bytes());
    key
}

fn encode_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(value.len() * 2);
    for &byte in value.as_bytes() {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

#[cfg(test)]
mod tests {

    use serde_json::json;

    use super::super::model::{
        EffectClass, EffectReceiptStatus, GraphDefinition, GraphLimits, GraphNode, GraphRunStatus,
        NodeExecutionStatus, NodeKind, PlanRevisionReason, Predicate, RunEventKind, ValueBinding,
        GRAPH_SCHEMA_VERSION,
    };
    use super::*;

    fn setup() -> (tempfile::TempDir, GraphStore) {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = Arc::new(RuntimeStore::open(tmp.path().join("store")).unwrap());
        (tmp, GraphStore::new(runtime))
    }

    fn graph(graph_id: &str) -> GraphDefinition {
        GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: graph_id.to_string(),
            entry_node_id: "start".to_string(),
            terminal_node_ids: vec!["start".to_string()],
            nodes: vec![GraphNode {
                node_id: "start".to_string(),
                kind: NodeKind::Guard {
                    predicate: Predicate::Truthy {
                        value: ValueBinding::Literal { value: json!(true) },
                    },
                },
                effect_class: EffectClass::Pure,
                input_bindings: Vec::new(),
                output_pointer: None,
                idempotency_key: None,
                retry_policy: Default::default(),
                timeout_ms: None,
            }],
            edges: Vec::new(),
            limits: GraphLimits::default(),
        }
    }

    fn initial_records(run_id: &str) -> (GraphRun, PlanRevision, RunEvent) {
        let run = GraphRun {
            work_owner: None,
            context: Default::default(),
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            session_id: "session-1".to_string(),
            topic_id: None,
            profile_id: "default".to_string(),
            profile_revision: 1,
            feature_digest: miumiu_core::FeatureSnapshot::default().digest,
            tool_snapshot_digest: blake3::hash(b"[]").to_hex().to_string(),
            parent_run_id: None,
            invoking_run_id: None,
            active_plan_revision: 1,
            status: GraphRunStatus::Planned,
            inputs: json!({"prompt": "hi"}),
            state: json!({}),
            state_revision: 0,
            ready_node_ids: vec!["start".to_string()],
            running_node_id: None,
            next_event_seq: 1,
            replan_count: 0,
            suspension: None,
            started_at_ts: 10,
            updated_at_ts: 10,
            completed_at_ts: None,
            error: None,
        };
        let plan = PlanRevision {
            context_refs: Vec::new(),
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            revision: 1,
            parent_revision: None,
            reason: PlanRevisionReason::Initial,
            graph: graph("graph-1"),
            content_hash: "plan-hash-1".to_string(),
            created_at_ts: 10,
        };
        let event = RunEvent {
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            sequence: 0,
            plan_revision: 1,
            state_revision: 0,
            kind: RunEventKind::RunCreated,
            node_execution_id: None,
            payload: json!({}),
            created_at_ts: 10,
        };
        (run, plan, event)
    }

    /// A purge waits for a session's unfinished graph runs and drops its ended
    /// ones with their plans and events; other sessions' runs stay.
    #[test]
    fn a_purged_session_keeps_unfinished_runs_and_drops_ended_ones() {
        let (_tmp, store) = setup();
        for (run_id, session, status) in [
            ("running", "purged", GraphRunStatus::Suspended),
            ("ended", "purged", GraphRunStatus::Completed),
            ("elsewhere", "kept", GraphRunStatus::Completed),
        ] {
            let (mut run, plan, event) = initial_records(run_id);
            (run.session_id, run.status) = (session.to_string(), status);
            store.create_run(run, plan, event).unwrap();
        }
        let unfinished: Vec<_> = store.unfinished_runs("purged").unwrap().into_iter().map(|r| r.run_id).collect();
        assert_eq!(unfinished, ["running"]);
        store.forget_session("purged").unwrap();
        assert!(store.get_run("ended").unwrap().is_none() && store.list_plans("ended").unwrap().is_empty());
        assert!(store.list_events("ended", None, 10).unwrap().is_empty());
        assert!(store.get_run("running").unwrap().is_some() && store.get_run("elsewhere").unwrap().is_some());
        assert_eq!(store.list_plans("elsewhere").unwrap().len(), 1);
    }

    #[test]
    fn cas_checkpoints_listing_and_prefix_isolation() {
        let (_tmp, store) = setup();
        for (run_id, updated_at_ts) in [("older", 20), ("newer", 30)] {
            let (mut run, plan, event) = initial_records(run_id);
            run.updated_at_ts = updated_at_ts;
            store.create_run(run, plan, event).unwrap();
        }
        let ids: Vec<_> = store.list_runs(10).unwrap().into_iter().map(|r| r.value.run_id).collect();
        assert_eq!(ids, vec!["newer", "older"]);

        let (run, plan, event) = initial_records("checkpoint");
        let created = store.create_run(run.clone(), plan.clone(), event.clone()).unwrap();
        assert_eq!(created.revision, 1);
        assert!(store.create_run(run.clone(), plan, event).unwrap_err().to_string().contains("revision conflict"));

        let mut updated = run;
        updated.status = GraphRunStatus::Running;
        updated.running_node_id = Some("start".to_string());
        updated.state_revision = 1;
        updated.next_event_seq = 2;
        let node = NodeExecution {
            schema_version: GRAPH_SCHEMA_VERSION,
            execution_id: "exec/start/1".to_string(),
            run_id: "checkpoint".to_string(),
            plan_revision: 1,
            node_id: "start".to_string(),
            attempt: 1,
            status: NodeExecutionStatus::Running,
            effect_class: EffectClass::IdempotentWrite,
            effect_key: Some("effect/start/1".to_string()),
            input: json!({"value": 1}),
            output: None,
            input_hash: "input-hash".to_string(),
            output_hash: None,
            started_at_ts: 20,
            completed_at_ts: None,
            error_code: None,
            error: None,
            child: None,
        };
        let receipt = EffectReceipt {
            schema_version: GRAPH_SCHEMA_VERSION,
            effect_key: "effect/start/1".to_string(),
            run_id: "checkpoint".to_string(),
            plan_revision: 1,
            node_id: "start".to_string(),
            effect_class: EffectClass::IdempotentWrite,
            status: EffectReceiptStatus::Prepared,
            request_hash: "request-hash".to_string(),
            idempotency_key: "idem-1".to_string(),
            external_receipt_id: None,
            result_hash: None,
            prepared_at_ts: 20,
            committed_at_ts: None,
        };
        let ev1 = RunEvent {
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: "checkpoint".to_string(),
            sequence: 1,
            plan_revision: 1,
            state_revision: 1,
            kind: RunEventKind::NodeStarted,
            node_execution_id: Some(node.execution_id.clone()),
            payload: json!({}),
            created_at_ts: 20,
        };
        let stored = store
            .commit_checkpoint(
                CasWrite::update(updated.clone(), 1),
                CasWrite::create(node.clone()),
                Some(CasWrite::create(receipt.clone())),
                vec![ev1.clone()],
            )
            .unwrap();
        assert_eq!(stored.revision, 2);
        assert_eq!(store.get_effect("checkpoint", &receipt.effect_key).unwrap().unwrap().value, receipt);
        assert!(store
            .commit_checkpoint(CasWrite::update(updated, 1), CasWrite::update(node, 1), None, vec![RunEvent { sequence: 2, ..ev1 }])
            .unwrap_err()
            .to_string()
            .contains("revision conflict"));

        let mut replan_run = stored.value;
        replan_run.active_plan_revision = 2;
        replan_run.next_event_seq = 3;
        let plan_v2 = PlanRevision {
            context_refs: Vec::new(),
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: "checkpoint".to_string(),
            revision: 2,
            parent_revision: Some(1),
            reason: PlanRevisionReason::Replan { failed_node_id: "start".to_string(), explanation: "retry".to_string() },
            graph: graph("graph-v2"),
            content_hash: "plan-v2".to_string(),
            created_at_ts: 30,
        };
        store
            .create_plan_and_activate(
                CasWrite::update(replan_run, 2),
                plan_v2.clone(),
                vec![RunEvent {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    run_id: "checkpoint".to_string(),
                    sequence: 2,
                    plan_revision: 2,
                    state_revision: 1,
                    kind: RunEventKind::PlanActivated,
                    node_execution_id: None,
                    payload: json!({}),
                    created_at_ts: 30,
                }],
            )
            .unwrap();
        assert_eq!(store.list_plans("checkpoint").unwrap().len(), 2);
        assert_eq!(store.get_plan("checkpoint", 2).unwrap().unwrap().value, plan_v2);
        assert_eq!(store.list_events("checkpoint", Some(0), 1).unwrap()[0].value.sequence, 1);

        for run_id in ["a", "a/b"] {
            let (run, plan, event) = initial_records(run_id);
            store.create_run(run, plan, event).unwrap();
        }
        assert_eq!(store.list_events("a", None, 10).unwrap().len(), 1);
        assert_eq!(store.list_events("a/b", None, 10).unwrap().len(), 1);

    }
}
