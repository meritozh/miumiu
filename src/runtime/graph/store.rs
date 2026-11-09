use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use mmdb::StateMutation;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::runtime::graph::model::{
    EffectReceipt, GraphRun, NodeExecution, NodeExecutionStatus, PlanRevision, RunEvent,
    TemplateAlias, TemplateCandidate, TemplateCandidateStatus, WorkflowTemplateVersion,
};
use crate::runtime::store::RuntimeStore;

pub const GRAPH_STATE_NAMESPACE: &str = "runtime.graph_v1";
const KEY_WIDTH_U32: usize = 10;
const KEY_WIDTH_U64: usize = 20;
const RUN_UPDATED_INDEX_PREFIX: &[u8] = b"run-updated/";
const RUN_UPDATED_INDEX_READY_KEY: &[u8] = b"meta/run-updated-index-v1";

#[derive(Debug, Clone, Deserialize, Serialize)]
struct RunUpdatedIndexEntry {
    run_id: String,
    updated_at_ts: u64,
}

#[derive(Debug)]
struct ScannedRunUpdatedIndexEntry {
    key: Vec<u8>,
    value: RunUpdatedIndexEntry,
}

/// A persisted value together with mmdb StateStore's compare-and-swap revision.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored<T> {
    pub value: T,
    pub revision: u64,
}

/// A value to write and the StateStore revision it is expected to replace.
///
/// Revision zero means the key must not exist.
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

/// Durable persistence for execution graphs.
///
/// Every record uses one StateStore namespace. This is intentional: mmdb's
/// `StateStore::apply` is atomic within a namespace, so a checkpoint can update
/// the run, node execution, optional effect receipt, and append its event in one
/// synchronous batch.
#[derive(Clone)]
pub struct GraphStore {
    store: Arc<RuntimeStore>,
}

impl GraphStore {
    pub(crate) fn belongs_to(&self, runtime: &Arc<RuntimeStore>) -> bool {
        Arc::ptr_eq(&self.store, runtime)
    }
    pub fn new(store: Arc<RuntimeStore>) -> Self {
        Self { store }
    }

    /// Atomically create a run, its initial immutable plan, and its first event.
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
        self.insert_run(run, plan, event)
    }
    pub(crate) fn insert_run(
        &self,
        run: GraphRun,
        plan: PlanRevision,
        event: RunEvent,
    ) -> Result<Stored<GraphRun>> {
        validate_create_run(&run, &plan, &event)?;

        let mut mutations = vec![
            put_mutation(run_key(&run.run_id), &run, 0)?,
            put_mutation(plan_key(&plan.run_id, plan.revision), &plan, 0)?,
            put_mutation(event_key(&event.run_id, event.sequence), &event, 0)?,
            put_mutation(
                run_updated_index_key(run.updated_at_ts, &run.run_id),
                &run_updated_index_entry(&run),
                0,
            )?,
        ];
        if self.should_initialize_run_updated_index()? {
            mutations.push(unconditional_put_mutation(
                RUN_UPDATED_INDEX_READY_KEY.to_vec(),
                &true,
            )?);
        }
        if let (Some(parent_run_id), Some(parent_execution_id)) =
            (&run.parent_run_id, &run.parent_execution_id)
        {
            mutations.push(put_mutation(
                child_execution_key(parent_run_id, parent_execution_id, &run.run_id),
                &run.run_id,
                0,
            )?);
        }
        if let Some(owner) = &run.work_owner {
            mutations.push(put_mutation(
                work_child_key(owner, &run.run_id),
                &run.run_id,
                0,
            )?);
            let state = self.store.state();
            let mut writes = mutations
                .into_iter()
                .map(|m| mmdb::NamespacedStateMutation::new(GRAPH_STATE_NAMESPACE, m))
                .collect::<Vec<_>>();
            writes.extend(crate::work::graph_format_fence(state)?);
            state.apply_namespaced(writes)?;
        } else {
            self.apply(mutations, "create graph run")?;
        }

        Ok(Stored {
            value: run,
            revision: 1,
        })
    }

    /// Atomically persist one node checkpoint and append its immutable event.
    ///
    /// The caller supplies StateStore CAS revisions for every mutable record.
    /// Events are always insert-only. The run's prior `next_event_seq` must
    /// equal the appended event sequence and the new run advances it by one.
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

    pub(super) fn checkpoint_mutations(
        &self,
        run: &CasWrite<GraphRun>,
        node: &CasWrite<NodeExecution>,
        effect: Option<&CasWrite<EffectReceipt>>,
        events: &[RunEvent],
    ) -> Result<Vec<StateMutation>> {
        let current = self.current_run_for_update(run)?;

        validate_checkpoint(&current.value, &run.value, &node.value, effect, events)?;

        let mut mutations = vec![
            put_mutation(
                run_key(&run.value.run_id),
                &run.value,
                run.expected_revision,
            )?,
            put_mutation(
                node_key(&node.value.run_id, &node.value.execution_id),
                &node.value,
                node.expected_revision,
            )?,
        ];
        if let Some(effect) = effect {
            mutations.push(put_mutation(
                effect_key(&effect.value.run_id, &effect.value.effect_key),
                &effect.value,
                effect.expected_revision,
            )?);
        }
        append_run_updated_index_transition(&mut mutations, &current.value, &run.value)?;
        append_event_mutations(&mut mutations, events)?;

        Ok(mutations)
    }

    /// Atomically update a run and append one or more events without creating
    /// or changing a node execution.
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

    pub(super) fn run_event_mutations(
        &self,
        run: &CasWrite<GraphRun>,
        events: &[RunEvent],
    ) -> Result<Vec<StateMutation>> {
        let current = self.current_run_for_update(run)?;
        if run.value.active_plan_revision != current.value.active_plan_revision {
            anyhow::bail!(
                "run-only transition cannot change active plan revision; use create_plan_and_activate"
            );
        }
        validate_run_transition(&current.value, &run.value, events)?;

        let mut mutations = vec![put_mutation(
            run_key(&run.value.run_id),
            &run.value,
            run.expected_revision,
        )?];
        append_run_updated_index_transition(&mut mutations, &current.value, &run.value)?;
        append_event_mutations(&mut mutations, events)?;
        Ok(mutations)
    }

    /// Atomically insert an immutable plan revision, activate it on the run,
    /// and append the activation/replan events.
    pub fn create_plan_and_activate(
        &self,
        run: CasWrite<GraphRun>,
        plan: PlanRevision,
        events: Vec<RunEvent>,
    ) -> Result<Stored<GraphRun>> {
        let current = self.current_run_for_update(&run)?;
        if plan.run_id != run.value.run_id {
            anyhow::bail!(
                "plan run_id '{}' does not match graph run '{}'",
                plan.run_id,
                run.value.run_id
            );
        }
        if run.value.active_plan_revision != plan.revision {
            anyhow::bail!(
                "activated plan revision {} does not match inserted plan revision {}",
                run.value.active_plan_revision,
                plan.revision
            );
        }
        if plan.revision <= current.value.active_plan_revision {
            anyhow::bail!(
                "new plan revision {} must be greater than active revision {}",
                plan.revision,
                current.value.active_plan_revision
            );
        }
        if plan.parent_revision != Some(current.value.active_plan_revision) {
            anyhow::bail!(
                "new plan parent revision {:?} must match active revision {}",
                plan.parent_revision,
                current.value.active_plan_revision
            );
        }
        validate_run_transition(&current.value, &run.value, &events)?;

        let mut mutations = vec![
            put_mutation(
                run_key(&run.value.run_id),
                &run.value,
                run.expected_revision,
            )?,
            put_mutation(plan_key(&plan.run_id, plan.revision), &plan, 0)?,
        ];
        append_run_updated_index_transition(&mut mutations, &current.value, &run.value)?;
        append_event_mutations(&mut mutations, &events)?;
        self.apply(mutations, "create and activate graph plan revision")?;

        Ok(Stored {
            value: run.value,
            revision: run.expected_revision.saturating_add(1),
        })
    }

    pub(crate) fn work_children(
        &self,
        work: miumiu_core::WorkId,
        cycle: u64,
    ) -> Result<Vec<GraphRun>> {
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
        self.ensure_run_updated_index()?;

        let mut scan_limit = limit;
        loop {
            let entries = self.scan_run_updated_index(scan_limit)?;
            let mut runs = Vec::with_capacity(limit.min(entries.len()));
            let mut repairs = BTreeMap::<Vec<u8>, Option<RunUpdatedIndexEntry>>::new();

            for entry in &entries {
                let current = self.get_run(&entry.value.run_id)?;
                match current {
                    Some(run) if run.value.updated_at_ts == entry.value.updated_at_ts => {
                        runs.push(run);
                        if runs.len() == limit && repairs.is_empty() {
                            return Ok(runs);
                        }
                    }
                    Some(run) => {
                        repairs.insert(entry.key.clone(), None);
                        let current_index = run_updated_index_entry(&run.value);
                        repairs.insert(
                            run_updated_index_key(
                                current_index.updated_at_ts,
                                &current_index.run_id,
                            ),
                            Some(current_index),
                        );
                    }
                    None => {
                        repairs.insert(entry.key.clone(), None);
                    }
                }
            }

            if !repairs.is_empty() {
                self.apply_run_updated_index_repairs(repairs)?;
                scan_limit = limit;
                continue;
            }
            if entries.len() < scan_limit || scan_limit == usize::MAX {
                return Ok(runs);
            }
            scan_limit = scan_limit.saturating_mul(2);
        }
    }

    fn should_initialize_run_updated_index(&self) -> Result<bool> {
        if self
            .get::<bool>(
                RUN_UPDATED_INDEX_READY_KEY,
                "read graph run updated index marker",
            )?
            .is_some_and(|marker| marker.value)
        {
            return Ok(false);
        }

        let state = self.store.state();
        let has_runs = !state
            .scan_prefix(GRAPH_STATE_NAMESPACE, b"run/", 1)
            .context("inspect graph runs before initializing updated index")?
            .is_empty();
        let has_index_entries = !state
            .scan_prefix(GRAPH_STATE_NAMESPACE, RUN_UPDATED_INDEX_PREFIX, 1)
            .context("inspect graph run updated index before initialization")?
            .is_empty();
        Ok(!has_runs && !has_index_entries)
    }

    fn ensure_run_updated_index(&self) -> Result<()> {
        if self
            .get::<bool>(
                RUN_UPDATED_INDEX_READY_KEY,
                "read graph run updated index marker",
            )?
            .is_some_and(|marker| marker.value)
        {
            return Ok(());
        }

        let state = self.store.state();
        let mut repairs = state
            .scan_prefix(GRAPH_STATE_NAMESPACE, RUN_UPDATED_INDEX_PREFIX, usize::MAX)
            .context("scan graph run updated index for initialization")?
            .into_iter()
            .map(|entry| (entry.key, None))
            .collect::<BTreeMap<_, _>>();

        for run in self.scan::<GraphRun>(
            b"run/",
            usize::MAX,
            "scan graph runs for updated index initialization",
        )? {
            let entry = run_updated_index_entry(&run.value);
            repairs.insert(
                run_updated_index_key(entry.updated_at_ts, &entry.run_id),
                Some(entry),
            );
        }

        let mut mutations = run_updated_index_repair_mutations(repairs)?;
        mutations.push(unconditional_put_mutation(
            RUN_UPDATED_INDEX_READY_KEY.to_vec(),
            &true,
        )?);
        self.apply(mutations, "initialize graph run updated index")
    }

    fn scan_run_updated_index(&self, limit: usize) -> Result<Vec<ScannedRunUpdatedIndexEntry>> {
        self.store
            .state()
            .scan_prefix(GRAPH_STATE_NAMESPACE, RUN_UPDATED_INDEX_PREFIX, limit)
            .context("scan graph run updated index")?
            .into_iter()
            .map(|entry| {
                Ok(ScannedRunUpdatedIndexEntry {
                    key: entry.key,
                    value: serde_json::from_value(entry.value)
                        .context("decode graph run updated index entry")?,
                })
            })
            .collect()
    }

    fn apply_run_updated_index_repairs(
        &self,
        repairs: BTreeMap<Vec<u8>, Option<RunUpdatedIndexEntry>>,
    ) -> Result<()> {
        let mutations = run_updated_index_repair_mutations(repairs)?;
        if mutations.is_empty() {
            return Ok(());
        }
        self.apply(mutations, "repair graph run updated index")
    }

    /// Insert an immutable plan revision. Existing `(run_id, revision)` keys
    /// cannot be overwritten.
    pub fn create_plan_revision(&self, plan: PlanRevision) -> Result<Stored<PlanRevision>> {
        require_non_empty("plan run_id", &plan.run_id)?;
        self.apply(
            vec![put_mutation(
                plan_key(&plan.run_id, plan.revision),
                &plan,
                0,
            )?],
            "create graph plan revision",
        )?;
        Ok(Stored {
            value: plan,
            revision: 1,
        })
    }

    pub fn get_plan(&self, run_id: &str, revision: u32) -> Result<Option<Stored<PlanRevision>>> {
        self.get(&plan_key(run_id, revision), "read graph plan revision")
    }

    pub fn list_plans(&self, run_id: &str) -> Result<Vec<Stored<PlanRevision>>> {
        let mut plans = self.scan(
            &plan_prefix(run_id),
            usize::MAX,
            "list graph plan revisions",
        )?;
        plans.sort_by_key(|plan: &Stored<PlanRevision>| plan.value.revision);
        Ok(plans)
    }

    pub fn get_node_execution(
        &self,
        run_id: &str,
        execution_id: &str,
    ) -> Result<Option<Stored<NodeExecution>>> {
        self.get(&node_key(run_id, execution_id), "read graph node execution")
    }

    pub fn list_node_executions(&self, run_id: &str) -> Result<Vec<Stored<NodeExecution>>> {
        let mut nodes = self.scan(
            &node_prefix(run_id),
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

    /// Seek the parent prefix rather than visiting every unrelated graph.
    /// Old stores are repaired once, in bounded pages. Parentage is immutable
    /// and new children write the index in their creation batch.
    pub(super) fn live_children(&self, parent: &str) -> Result<Vec<String>> {
        let state = self.store.state();
        const READY: &[u8] = b"meta/parent-index-ready-v1";
        if state.get(GRAPH_STATE_NAMESPACE, READY)?.is_none() {
            let mut after = None;
            loop {
                let page = state.scan_page_after(
                    GRAPH_STATE_NAMESPACE,
                    b"run/",
                    after.as_deref(),
                    100,
                    256,
                )?;
                let mut fixes = Vec::new();
                for entry in page.entries {
                    let run: GraphRun = serde_json::from_value(entry.value)?;
                    if let (Some(p), Some(e)) = (&run.parent_run_id, &run.parent_execution_id) {
                        fixes.push(unconditional_put_mutation(
                            child_execution_key(p, e, &run.run_id),
                            &run.run_id,
                        )?);
                    }
                }
                if !fixes.is_empty() {
                    self.apply(fixes, "backfill child graph index")?;
                }
                match page.next_after {
                    Some(k) => after = Some(k),
                    None => break,
                }
            }
            state.put(GRAPH_STATE_NAMESPACE, READY, serde_json::json!(true))?;
        }
        let prefix = format!("child-execution/{}/", encode_segment(parent)).into_bytes();
        let mut after = None;
        let mut ids = Vec::new();
        loop {
            let page = state.scan_page_after(
                GRAPH_STATE_NAMESPACE,
                &prefix,
                after.as_deref(),
                100,
                256,
            )?;
            for entry in page.entries {
                let id = serde_json::from_value::<String>(entry.value)?;
                if self.get_run(&id)?.is_some_and(|r| {
                    r.value.parent_run_id.as_deref() == Some(parent)
                        && !super::engine::is_terminal(r.value.status)
                }) {
                    ids.push(id);
                }
            }
            match page.next_after {
                Some(k) => after = Some(k),
                None => break,
            }
        }
        Ok(ids)
    }

    /// Child roots created by one exact parent node attempt.
    ///
    /// The index entry is written in the same batch as the child run, so leaf
    /// dispatch can discover its children without scanning all historical
    /// graph runs and without a crash window.
    pub fn list_child_run_ids_for_execution(
        &self,
        parent_run_id: &str,
        parent_execution_id: &str,
        limit: usize,
    ) -> Result<Vec<String>> {
        Ok(self
            .scan::<String>(
                &child_execution_prefix(parent_run_id, parent_execution_id),
                limit,
                "list graph child runs for node execution",
            )?
            .into_iter()
            .map(|stored| stored.value)
            .collect())
    }

    /// CAS-link child graph roots to the exact running node attempt that
    /// created them. This small standalone mutation closes the causal lineage
    /// before the parent attempt can be resolved by an operator.
    pub fn link_child_runs(
        &self,
        run_id: &str,
        execution_id: &str,
        child_run_ids: &[String],
    ) -> Result<Stored<NodeExecution>> {
        if child_run_ids.is_empty() {
            anyhow::bail!("child graph linkage cannot be empty");
        }
        let stored = self
            .get_node_execution(run_id, execution_id)?
            .ok_or_else(|| anyhow::anyhow!("node execution '{execution_id}' does not exist"))?;
        if stored.value.status != NodeExecutionStatus::Running {
            anyhow::bail!(
                "node execution '{execution_id}' is not running and cannot create child graphs"
            );
        }
        let mut node = stored.value;
        for child_run_id in child_run_ids {
            require_non_empty("child_run_id", child_run_id)?;
            if !node.child_run_ids.contains(child_run_id) {
                node.child_run_ids.push(child_run_id.clone());
            }
        }
        if node.child_run_ids.len() > 16 {
            anyhow::bail!("node execution cannot link more than 16 child graph roots");
        }
        self.apply(
            vec![put_mutation(
                node_key(run_id, execution_id),
                &node,
                stored.revision,
            )?],
            "link graph child runs",
        )?;
        Ok(Stored {
            value: node,
            revision: stored.revision.saturating_add(1),
        })
    }

    pub fn get_event(&self, run_id: &str, sequence: u64) -> Result<Option<Stored<RunEvent>>> {
        self.get(&event_key(run_id, sequence), "read graph run event")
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
        let mut events = self.scan(&event_prefix(run_id), usize::MAX, "list graph run events")?;
        if let Some(after) = after_sequence {
            events.retain(|event: &Stored<RunEvent>| event.value.sequence > after);
        }
        events.sort_by_key(|event: &Stored<RunEvent>| event.value.sequence);
        events.truncate(limit);
        Ok(events)
    }

    pub fn get_effect(
        &self,
        run_id: &str,
        receipt_key: &str,
    ) -> Result<Option<Stored<EffectReceipt>>> {
        self.get(
            &effect_key(run_id, receipt_key),
            "read graph effect receipt",
        )
    }

    pub fn list_effects(&self, run_id: &str) -> Result<Vec<Stored<EffectReceipt>>> {
        let mut effects = self.scan(
            &effect_prefix(run_id),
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

    /// Create or CAS-update a mutable template candidate.
    pub fn put_candidate(
        &self,
        candidate: CasWrite<TemplateCandidate>,
    ) -> Result<Stored<TemplateCandidate>> {
        require_non_empty("candidate_id", &candidate.value.candidate_id)?;
        require_next_record_revision(
            "candidate",
            candidate.value.revision,
            candidate.expected_revision,
        )?;
        self.apply(
            vec![put_mutation(
                candidate_key(&candidate.value.candidate_id),
                &candidate.value,
                candidate.expected_revision,
            )?],
            "write graph template candidate",
        )?;
        Ok(Stored {
            value: candidate.value,
            revision: candidate.expected_revision.saturating_add(1),
        })
    }

    pub fn get_candidate(&self, candidate_id: &str) -> Result<Option<Stored<TemplateCandidate>>> {
        self.get(
            &candidate_key(candidate_id),
            "read graph template candidate",
        )
    }

    pub fn list_candidates(&self, limit: usize) -> Result<Vec<Stored<TemplateCandidate>>> {
        let mut candidates =
            self.scan(b"candidate/", usize::MAX, "list graph template candidates")?;
        candidates.sort_by(|left: &Stored<TemplateCandidate>, right| {
            right
                .value
                .updated_at_ts
                .cmp(&left.value.updated_at_ts)
                .then_with(|| left.value.candidate_id.cmp(&right.value.candidate_id))
        });
        candidates.truncate(limit);
        Ok(candidates)
    }

    pub fn delete_candidate(&self, candidate_id: &str, expected_revision: u64) -> Result<u64> {
        require_existing_revision("candidate", expected_revision)?;
        self.apply(
            vec![StateMutation::Delete {
                key: candidate_key(candidate_id),
                expected_revision: Some(expected_revision),
            }],
            "delete graph template candidate",
        )?;
        Ok(expected_revision.saturating_add(1))
    }

    /// Publish an immutable template version. An existing
    /// `(template_id, version)` always causes a revision conflict, even if the
    /// content hash is identical.
    pub fn create_template_version(
        &self,
        version: WorkflowTemplateVersion,
    ) -> Result<Stored<WorkflowTemplateVersion>> {
        require_non_empty("template_id", &version.template_id)?;
        self.apply(
            vec![put_mutation(
                template_version_key(&version.template_id, version.version),
                &version,
                0,
            )?],
            "create immutable graph template version",
        )?;
        Ok(Stored {
            value: version,
            revision: 1,
        })
    }

    /// Atomically mark a candidate promoted and publish its immutable template
    /// version. A CAS conflict on either record leaves both records unchanged.
    pub fn promote_candidate(
        &self,
        candidate: CasWrite<TemplateCandidate>,
        version: WorkflowTemplateVersion,
    ) -> Result<(Stored<TemplateCandidate>, Stored<WorkflowTemplateVersion>)> {
        require_non_empty("candidate_id", &candidate.value.candidate_id)?;
        if candidate.expected_revision == 0 {
            anyhow::bail!("candidate promotion requires a non-zero revision");
        }
        require_next_record_revision(
            "candidate",
            candidate.value.revision,
            candidate.expected_revision,
        )?;
        if candidate.value.status != TemplateCandidateStatus::Promoted {
            anyhow::bail!("candidate promotion must persist Promoted status");
        }
        require_non_empty("template_id", &version.template_id)?;
        if version.origin_candidate_id != candidate.value.candidate_id {
            anyhow::bail!(
                "template version origin candidate '{}' does not match promoted candidate '{}'",
                version.origin_candidate_id,
                candidate.value.candidate_id
            );
        }
        if version.origin_run_ids != candidate.value.origin_run_ids {
            anyhow::bail!("template version origin runs must match promoted candidate provenance");
        }

        self.apply(
            vec![
                put_mutation(
                    candidate_key(&candidate.value.candidate_id),
                    &candidate.value,
                    candidate.expected_revision,
                )?,
                put_mutation(
                    template_version_key(&version.template_id, version.version),
                    &version,
                    0,
                )?,
            ],
            "promote graph template candidate",
        )?;

        Ok((
            Stored {
                value: candidate.value,
                revision: candidate.expected_revision.saturating_add(1),
            },
            Stored {
                value: version,
                revision: 1,
            },
        ))
    }

    pub fn get_template_version(
        &self,
        template_id: &str,
        version: u64,
    ) -> Result<Option<Stored<WorkflowTemplateVersion>>> {
        self.get(
            &template_version_key(template_id, version),
            "read graph template version",
        )
    }

    pub fn list_template_versions(
        &self,
        template_id: &str,
    ) -> Result<Vec<Stored<WorkflowTemplateVersion>>> {
        let mut versions = self.scan(
            &template_version_prefix(template_id),
            usize::MAX,
            "list graph template versions",
        )?;
        versions.sort_by_key(|version: &Stored<WorkflowTemplateVersion>| version.value.version);
        Ok(versions)
    }

    pub fn list_all_template_versions(
        &self,
        limit: usize,
    ) -> Result<Vec<Stored<WorkflowTemplateVersion>>> {
        let mut versions =
            self.scan(b"template/", usize::MAX, "list all graph template versions")?;
        versions.sort_by(|left: &Stored<WorkflowTemplateVersion>, right| {
            left.value
                .template_id
                .cmp(&right.value.template_id)
                .then_with(|| left.value.version.cmp(&right.value.version))
        });
        versions.truncate(limit);
        Ok(versions)
    }

    /// Create or CAS-update a template alias.
    pub fn put_alias(&self, alias: CasWrite<TemplateAlias>) -> Result<Stored<TemplateAlias>> {
        require_non_empty("alias template_id", &alias.value.template_id)?;
        require_next_record_revision("alias", alias.value.revision, alias.expected_revision)?;
        self.apply(
            vec![put_mutation(
                alias_key(&alias.value.template_id),
                &alias.value,
                alias.expected_revision,
            )?],
            "write graph template alias",
        )?;
        Ok(Stored {
            value: alias.value,
            revision: alias.expected_revision.saturating_add(1),
        })
    }

    pub fn get_alias(&self, template_id: &str) -> Result<Option<Stored<TemplateAlias>>> {
        self.get(&alias_key(template_id), "read graph template alias")
    }

    pub fn list_aliases(&self) -> Result<Vec<Stored<TemplateAlias>>> {
        let mut aliases = self.scan(b"alias/", usize::MAX, "list graph template aliases")?;
        aliases.sort_by(|left: &Stored<TemplateAlias>, right| {
            left.value.template_id.cmp(&right.value.template_id)
        });
        Ok(aliases)
    }

    pub fn delete_alias(&self, template_id: &str, expected_revision: u64) -> Result<u64> {
        require_existing_revision("alias", expected_revision)?;
        self.apply(
            vec![StateMutation::Delete {
                key: alias_key(template_id),
                expected_revision: Some(expected_revision),
            }],
            "delete graph template alias",
        )?;
        Ok(expected_revision.saturating_add(1))
    }

    fn current_run_for_update(&self, run: &CasWrite<GraphRun>) -> Result<Stored<GraphRun>> {
        if run.expected_revision == 0 {
            anyhow::bail!("transition must update an existing graph run");
        }
        let current = self
            .get_run(&run.value.run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown graph run: {}", run.value.run_id))?;
        if current.revision != run.expected_revision {
            anyhow::bail!(
                "graph run revision conflict: expected {}, found {}",
                run.expected_revision,
                current.revision
            );
        }
        Ok(current)
    }

    fn get<T: DeserializeOwned>(&self, key: &[u8], operation: &str) -> Result<Option<Stored<T>>> {
        self.store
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
        self.store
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
        self.store
            .state()
            .apply(GRAPH_STATE_NAMESPACE, mutations)
            .map_err(|error| anyhow::anyhow!("{operation}: {error}"))
    }
}

fn work_child_key(owner: &super::model::WorkGraphOwner, run: &str) -> Vec<u8> {
    format!(
        "work-child/{}/{}/{}",
        owner.binding.work_id, owner.binding.cycle_no, run
    )
    .into_bytes()
}

fn validate_create_run(run: &GraphRun, plan: &PlanRevision, event: &RunEvent) -> Result<()> {
    require_non_empty("run_id", &run.run_id)?;
    require_non_empty("thread_id", &run.thread_id)?;
    match (&run.parent_run_id, &run.parent_execution_id) {
        (None, None) | (Some(_), Some(_)) => {}
        (Some(_), None) => {
            anyhow::bail!("child graph run must persist its parent node execution id")
        }
        (None, Some(_)) => {
            anyhow::bail!("root graph run cannot persist a parent node execution id")
        }
    }
    if run.template.is_some() && run.candidate_test.is_some() {
        anyhow::bail!("graph run cannot persist both template and candidate-test provenance");
    }
    if let Some(candidate_test) = &run.candidate_test {
        require_non_empty("candidate test candidate_id", &candidate_test.candidate_id)?;
        if candidate_test.revision == 0 {
            anyhow::bail!("candidate test revision must be non-zero");
        }
        if candidate_test.content_hash.len() != 64
            || !candidate_test
                .content_hash
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            anyhow::bail!("candidate test content hash must be a 64-character hex digest");
        }
    }
    if plan.run_id != run.run_id {
        anyhow::bail!(
            "initial plan run_id '{}' does not match graph run '{}'",
            plan.run_id,
            run.run_id
        );
    }
    if event.run_id != run.run_id {
        anyhow::bail!(
            "initial event run_id '{}' does not match graph run '{}'",
            event.run_id,
            run.run_id
        );
    }
    if run.active_plan_revision != plan.revision {
        anyhow::bail!(
            "active plan revision {} does not match initial plan revision {}",
            run.active_plan_revision,
            plan.revision
        );
    }
    if event.plan_revision != plan.revision {
        anyhow::bail!(
            "initial event plan revision {} does not match plan revision {}",
            event.plan_revision,
            plan.revision
        );
    }
    if event.state_revision != run.state_revision {
        anyhow::bail!(
            "initial event state revision {} does not match run state revision {}",
            event.state_revision,
            run.state_revision
        );
    }
    let next = event
        .sequence
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("initial event sequence overflow"))?;
    if run.next_event_seq != next {
        anyhow::bail!(
            "graph run next_event_seq {} must follow initial event sequence {}",
            run.next_event_seq,
            event.sequence
        );
    }
    Ok(())
}

fn validate_checkpoint(
    current: &GraphRun,
    run: &GraphRun,
    node: &NodeExecution,
    effect: Option<&CasWrite<EffectReceipt>>,
    events: &[RunEvent],
) -> Result<()> {
    if run.active_plan_revision != current.active_plan_revision {
        anyhow::bail!(
            "checkpoint cannot change active plan revision; use create_plan_and_activate"
        );
    }
    validate_run_transition(current, run, events)?;
    if node.run_id != run.run_id {
        anyhow::bail!("checkpoint run_id must match node execution");
    }
    if node.plan_revision != run.active_plan_revision {
        anyhow::bail!(
            "node plan revision {} does not match active plan revision {}",
            node.plan_revision,
            run.active_plan_revision
        );
    }
    for event in events {
        if let Some(event_execution_id) = event.node_execution_id.as_deref() {
            if event_execution_id != node.execution_id {
                anyhow::bail!(
                    "event node execution '{}' does not match checkpoint node '{}'",
                    event_execution_id,
                    node.execution_id
                );
            }
        }
    }
    if let Some(effect) = effect {
        let receipt = &effect.value;
        if receipt.run_id != run.run_id
            || receipt.plan_revision != node.plan_revision
            || receipt.node_id != node.node_id
        {
            anyhow::bail!("effect receipt lineage does not match checkpoint node");
        }
        if node.effect_key.as_deref() != Some(receipt.effect_key.as_str()) {
            anyhow::bail!("effect receipt key does not match node effect_key");
        }
    }
    Ok(())
}

fn validate_run_transition(current: &GraphRun, run: &GraphRun, events: &[RunEvent]) -> Result<()> {
    if events.is_empty() {
        anyhow::bail!("graph transition must append at least one run event");
    }
    if run.run_id != current.run_id {
        anyhow::bail!("transition cannot change graph run identity");
    }
    if run.work_owner != current.work_owner
        || run.thread_id != current.thread_id
        || run.parent_run_id != current.parent_run_id
        || run.parent_execution_id != current.parent_execution_id
        || run.template != current.template
        || run.candidate_test != current.candidate_test
        || run.inputs != current.inputs
        || run.started_at_ts != current.started_at_ts
    {
        anyhow::bail!("transition cannot change immutable graph run metadata");
    }
    if run.state_revision < current.state_revision {
        anyhow::bail!(
            "transition cannot decrease state revision from {} to {}",
            current.state_revision,
            run.state_revision
        );
    }
    let mut expected_sequence = current.next_event_seq;
    for event in events {
        if event.sequence != expected_sequence {
            anyhow::bail!(
                "event sequence {} does not match expected sequence {}",
                event.sequence,
                expected_sequence
            );
        }
        expected_sequence = expected_sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("event sequence overflow"))?;
    }
    let last_event = events.last().expect("non-empty events checked above");
    let next = last_event
        .sequence
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("event sequence overflow"))?;
    if run.next_event_seq != next {
        anyhow::bail!(
            "updated run next_event_seq {} must follow final event sequence {}",
            run.next_event_seq,
            last_event.sequence
        );
    }
    for event in events {
        if event.run_id != run.run_id {
            anyhow::bail!("transition run_id must match every event");
        }
        if event.plan_revision != run.active_plan_revision {
            anyhow::bail!(
                "event plan revision {} does not match active plan revision {}",
                event.plan_revision,
                run.active_plan_revision
            );
        }
        if event.state_revision != run.state_revision {
            anyhow::bail!(
                "event state revision {} does not match updated run state revision {}",
                event.state_revision,
                run.state_revision
            );
        }
    }
    Ok(())
}

fn append_event_mutations(mutations: &mut Vec<StateMutation>, events: &[RunEvent]) -> Result<()> {
    for event in events {
        mutations.push(put_mutation(
            event_key(&event.run_id, event.sequence),
            event,
            0,
        )?);
    }
    Ok(())
}

fn append_run_updated_index_transition(
    mutations: &mut Vec<StateMutation>,
    current: &GraphRun,
    updated: &GraphRun,
) -> Result<()> {
    let current_key = run_updated_index_key(current.updated_at_ts, &current.run_id);
    let updated_entry = run_updated_index_entry(updated);
    let updated_key = run_updated_index_key(updated_entry.updated_at_ts, &updated_entry.run_id);
    if current_key == updated_key {
        return Ok(());
    }

    mutations.push(StateMutation::Delete {
        key: current_key,
        expected_revision: None,
    });
    mutations.push(unconditional_put_mutation(updated_key, &updated_entry)?);
    Ok(())
}

fn run_updated_index_repair_mutations(
    repairs: BTreeMap<Vec<u8>, Option<RunUpdatedIndexEntry>>,
) -> Result<Vec<StateMutation>> {
    repairs
        .into_iter()
        .map(|(key, value)| match value {
            Some(value) => unconditional_put_mutation(key, &value),
            None => Ok(StateMutation::Delete {
                key,
                expected_revision: None,
            }),
        })
        .collect()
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

fn unconditional_put_mutation<T: Serialize>(key: Vec<u8>, value: &T) -> Result<StateMutation> {
    Ok(StateMutation::Put {
        key,
        value: serde_json::to_value(value).context("encode graph state value")?,
        expected_revision: None,
    })
}

fn require_non_empty(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        anyhow::bail!("{label} must not be empty");
    }
    Ok(())
}

fn require_existing_revision(label: &str, revision: u64) -> Result<()> {
    if revision == 0 {
        anyhow::bail!("{label} delete requires a non-zero revision");
    }
    Ok(())
}

fn require_next_record_revision(
    label: &str,
    value_revision: u64,
    expected_storage_revision: u64,
) -> Result<()> {
    let expected_value_revision = expected_storage_revision
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("{label} revision overflow"))?;
    if value_revision != expected_value_revision {
        anyhow::bail!(
            "{label} record revision {value_revision} must equal next storage revision {expected_value_revision}"
        );
    }
    Ok(())
}

fn run_key(run_id: &str) -> Vec<u8> {
    format!("run/{}", encode_segment(run_id)).into_bytes()
}

fn run_updated_index_entry(run: &GraphRun) -> RunUpdatedIndexEntry {
    RunUpdatedIndexEntry {
        run_id: run.run_id.clone(),
        updated_at_ts: run.updated_at_ts,
    }
}

fn run_updated_index_key(updated_at_ts: u64, run_id: &str) -> Vec<u8> {
    let descending_timestamp = u64::MAX - updated_at_ts;
    let mut key = RUN_UPDATED_INDEX_PREFIX.to_vec();
    key.extend_from_slice(format!("{descending_timestamp:0KEY_WIDTH_U64$}/").as_bytes());
    key.extend_from_slice(encode_segment(run_id).as_bytes());
    key
}

fn plan_prefix(run_id: &str) -> Vec<u8> {
    format!("plan/{}/", encode_segment(run_id)).into_bytes()
}

fn plan_key(run_id: &str, revision: u32) -> Vec<u8> {
    let mut key = plan_prefix(run_id);
    key.extend_from_slice(format!("{revision:0KEY_WIDTH_U32$}").as_bytes());
    key
}

fn node_prefix(run_id: &str) -> Vec<u8> {
    format!("node/{}/", encode_segment(run_id)).into_bytes()
}

fn node_key(run_id: &str, execution_id: &str) -> Vec<u8> {
    let mut key = node_prefix(run_id);
    key.extend_from_slice(encode_segment(execution_id).as_bytes());
    key
}

fn event_prefix(run_id: &str) -> Vec<u8> {
    format!("event/{}/", encode_segment(run_id)).into_bytes()
}

fn event_key(run_id: &str, sequence: u64) -> Vec<u8> {
    let mut key = event_prefix(run_id);
    key.extend_from_slice(format!("{sequence:0KEY_WIDTH_U64$}").as_bytes());
    key
}

fn effect_prefix(run_id: &str) -> Vec<u8> {
    format!("effect/{}/", encode_segment(run_id)).into_bytes()
}

fn effect_key(run_id: &str, receipt_key: &str) -> Vec<u8> {
    let mut key = effect_prefix(run_id);
    key.extend_from_slice(encode_segment(receipt_key).as_bytes());
    key
}

fn child_execution_prefix(parent_run_id: &str, parent_execution_id: &str) -> Vec<u8> {
    format!(
        "child-execution/{}/{}/",
        encode_segment(parent_run_id),
        encode_segment(parent_execution_id)
    )
    .into_bytes()
}

fn child_execution_key(
    parent_run_id: &str,
    parent_execution_id: &str,
    child_run_id: &str,
) -> Vec<u8> {
    let mut key = child_execution_prefix(parent_run_id, parent_execution_id);
    key.extend_from_slice(encode_segment(child_run_id).as_bytes());
    key
}

fn candidate_key(candidate_id: &str) -> Vec<u8> {
    format!("candidate/{}", encode_segment(candidate_id)).into_bytes()
}

fn template_version_prefix(template_id: &str) -> Vec<u8> {
    format!("template/{}/version/", encode_segment(template_id)).into_bytes()
}

fn template_version_key(template_id: &str, version: u64) -> Vec<u8> {
    let mut key = template_version_prefix(template_id);
    key.extend_from_slice(format!("{version:0KEY_WIDTH_U64$}").as_bytes());
    key
}

fn alias_key(template_id: &str) -> Vec<u8> {
    format!("alias/{}", encode_segment(template_id)).into_bytes()
}

fn encode_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(value.len().saturating_mul(2));
    for byte in value.as_bytes() {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::runtime::graph::model::{
        CandidateTestRef, EffectClass, EffectReceiptStatus, GraphDefinition, GraphLimits,
        GraphNode, GraphRunStatus, NodeExecutionStatus, NodeKind, PlanRevisionReason, Predicate,
        RunEventKind, TemplateCandidateStatus, TemplateRef, ValueBinding, GRAPH_SCHEMA_VERSION,
    };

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
                postcondition: None,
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
            thread_id: "thread-1".to_string(),
            profile_id: "default".to_string(),
            profile_revision: 1,
            feature_digest: crate::features::FeatureSnapshot::default().digest,
            tool_snapshot_digest: crate::runtime::graph::engine::tool_snapshot_digest(&[]),
            parent_run_id: None,
            parent_execution_id: None,
            template: None,
            candidate_test: None,
            active_plan_revision: 1,
            status: GraphRunStatus::Planned,
            inputs: json!({"question": "hello"}),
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
            constraint_revision: 0,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            revision: 1,
            parent_revision: None,
            reason: PlanRevisionReason::Initial,
            graph: graph("graph-1"),
            content_hash: "plan-hash".to_string(),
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

    fn running_node(run_id: &str) -> NodeExecution {
        NodeExecution {
            schema_version: GRAPH_SCHEMA_VERSION,
            execution_id: "exec/start/1".to_string(),
            run_id: run_id.to_string(),
            plan_revision: 1,
            node_id: "start".to_string(),
            attempt: 1,
            expansion: None,
            status: NodeExecutionStatus::Running,
            effect_class: EffectClass::IdempotentWrite,
            effect_key: Some("effect/start/1".to_string()),
            child_run_ids: Vec::new(),
            input: json!({"value": 1}),
            output: None,
            input_hash: "input-hash".to_string(),
            output_hash: None,
            state_revision_read: 0,
            state_revision_written: Some(1),
            started_at_ts: 20,
            completed_at_ts: None,
            error_code: None,
            error: None,
        }
    }

    fn effect(run_id: &str) -> EffectReceipt {
        EffectReceipt {
            schema_version: GRAPH_SCHEMA_VERSION,
            effect_key: "effect/start/1".to_string(),
            run_id: run_id.to_string(),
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
        }
    }

    #[test]
    fn create_run_atomically_persists_run_plan_and_event() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("run/one");

        let created = store
            .create_run(run.clone(), plan.clone(), event.clone())
            .unwrap();

        assert_eq!(
            created,
            Stored {
                value: run,
                revision: 1
            }
        );
        assert_eq!(store.get_plan("run/one", 1).unwrap().unwrap().value, plan);
        assert_eq!(store.get_event("run/one", 0).unwrap().unwrap().value, event);
        assert_eq!(store.list_runs(10).unwrap().len(), 1);
        assert_eq!(store.list_plans("run/one").unwrap().len(), 1);
        assert_eq!(store.list_events("run/one", None, 10).unwrap().len(), 1);
    }

    #[test]
    fn list_runs_is_updated_at_ordered_and_tracks_transitions() {
        let (_tmp, store) = setup();
        for (run_id, updated_at_ts) in [("older", 20), ("newer", 30)] {
            let (mut run, plan, event) = initial_records(run_id);
            run.updated_at_ts = updated_at_ts;
            store.create_run(run, plan, event).unwrap();
        }

        let run_ids = store
            .list_runs(10)
            .unwrap()
            .into_iter()
            .map(|run| run.value.run_id)
            .collect::<Vec<_>>();
        assert_eq!(run_ids, vec!["newer", "older"]);

        let stored = store.get_run("older").unwrap().unwrap();
        let mut updated = stored.value;
        updated.status = GraphRunStatus::Suspended;
        updated.next_event_seq = 2;
        updated.updated_at_ts = 40;
        store
            .commit_run_events(
                CasWrite::update(updated, stored.revision),
                vec![RunEvent {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    run_id: "older".to_string(),
                    sequence: 1,
                    plan_revision: 1,
                    state_revision: 0,
                    kind: RunEventKind::RunSuspended,
                    node_execution_id: None,
                    payload: json!({"reason": "test"}),
                    created_at_ts: 40,
                }],
            )
            .unwrap();

        let run_ids = store
            .list_runs(10)
            .unwrap()
            .into_iter()
            .map(|run| run.value.run_id)
            .collect::<Vec<_>>();
        assert_eq!(run_ids, vec!["older", "newer"]);
        assert_eq!(
            store
                .store
                .state()
                .scan_prefix(GRAPH_STATE_NAMESPACE, RUN_UPDATED_INDEX_PREFIX, usize::MAX,)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn list_runs_backfills_the_updated_index_for_legacy_state() {
        let (_tmp, store) = setup();
        let (run, _, _) = initial_records("legacy");
        store
            .store
            .state()
            .put(
                GRAPH_STATE_NAMESPACE,
                run_key(&run.run_id),
                serde_json::to_value(&run).unwrap(),
            )
            .unwrap();

        assert!(store
            .store
            .state()
            .get(GRAPH_STATE_NAMESPACE, RUN_UPDATED_INDEX_READY_KEY)
            .unwrap()
            .is_none());
        assert_eq!(store.list_runs(10).unwrap()[0].value, run);
        assert_eq!(
            store
                .store
                .state()
                .scan_prefix(GRAPH_STATE_NAMESPACE, RUN_UPDATED_INDEX_PREFIX, usize::MAX,)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .store
                .state()
                .get(GRAPH_STATE_NAMESPACE, RUN_UPDATED_INDEX_READY_KEY)
                .unwrap()
                .unwrap()
                .value,
            json!(true)
        );
    }

    #[test]
    fn create_run_atomically_persists_candidate_test_provenance() {
        let (_tmp, store) = setup();
        let (mut run, plan, event) = initial_records("candidate-test-run");
        run.candidate_test = Some(CandidateTestRef {
            candidate_id: "candidate-one".to_string(),
            revision: 3,
            content_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_string(),
        });

        store.create_run(run.clone(), plan, event).unwrap();

        assert_eq!(
            store
                .get_run("candidate-test-run")
                .unwrap()
                .unwrap()
                .value
                .candidate_test,
            run.candidate_test
        );
        assert!(store.get_plan("candidate-test-run", 1).unwrap().is_some());
        assert!(store.get_event("candidate-test-run", 0).unwrap().is_some());
    }

    #[test]
    fn create_run_atomically_indexes_children_by_exact_parent_execution() {
        let (_tmp, store) = setup();

        for (run_id, parent_execution_id) in [
            ("child-a", "exec/parent/1"),
            ("child-b", "exec/parent/1"),
            ("child-c", "exec/parent/2"),
        ] {
            let (mut run, mut plan, mut event) = initial_records(run_id);
            run.parent_run_id = Some("parent".to_string());
            run.parent_execution_id = Some(parent_execution_id.to_string());
            plan.graph.graph_id = format!("graph-{run_id}");
            event.payload = json!({"child": run_id});
            store.create_run(run, plan, event).unwrap();
        }

        let mut first_attempt = store
            .list_child_run_ids_for_execution("parent", "exec/parent/1", 16)
            .unwrap();
        first_attempt.sort();
        assert_eq!(first_attempt, vec!["child-a", "child-b"]);
        assert_eq!(
            store
                .list_child_run_ids_for_execution("parent", "exec/parent/2", 16)
                .unwrap(),
            vec!["child-c"]
        );
        assert!(store
            .list_child_run_ids_for_execution("parent", "exec/parent/3", 16)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .list_child_run_ids_for_execution("parent", "exec/parent/1", 1)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn duplicate_run_creation_leaves_no_partial_plan_or_event() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("same");
        store.create_run(run.clone(), plan, event).unwrap();

        let mut second_run = run;
        second_run.active_plan_revision = 2;
        second_run.next_event_seq = 2;
        let second_plan = PlanRevision {
            context_refs: Vec::new(),
            constraint_revision: 0,
            run_id: "same".to_string(),
            revision: 2,
            parent_revision: Some(1),
            reason: PlanRevisionReason::Fallback {
                failed_node_id: "start".to_string(),
            },
            graph: graph("graph-2"),
            content_hash: "second".to_string(),
            created_at_ts: 11,
            schema_version: GRAPH_SCHEMA_VERSION,
        };
        let second_event = RunEvent {
            run_id: "same".to_string(),
            sequence: 1,
            plan_revision: 2,
            state_revision: 0,
            kind: RunEventKind::PlanActivated,
            node_execution_id: None,
            payload: json!({}),
            created_at_ts: 11,
            schema_version: GRAPH_SCHEMA_VERSION,
        };

        let error = store
            .create_run(second_run, second_plan, second_event)
            .unwrap_err();

        assert!(error.to_string().contains("revision conflict"));
        assert!(store.get_plan("same", 2).unwrap().is_none());
        assert!(store.get_event("same", 1).unwrap().is_none());
    }

    #[test]
    fn checkpoint_commit_is_atomic_and_cas_guarded() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("checkpoint");
        store.create_run(run.clone(), plan, event).unwrap();

        let mut updated = run.clone();
        updated.status = GraphRunStatus::Running;
        updated.ready_node_ids.clear();
        updated.running_node_id = Some("start".to_string());
        updated.state = json!({"started": true});
        updated.state_revision = 1;
        updated.next_event_seq = 3;
        updated.updated_at_ts = 20;
        let node = running_node("checkpoint");
        let receipt = effect("checkpoint");
        let checkpoint_events = vec![
            RunEvent {
                schema_version: GRAPH_SCHEMA_VERSION,
                run_id: "checkpoint".to_string(),
                sequence: 1,
                plan_revision: 1,
                state_revision: 1,
                kind: RunEventKind::EffectPrepared,
                node_execution_id: Some(node.execution_id.clone()),
                payload: json!({}),
                created_at_ts: 20,
            },
            RunEvent {
                schema_version: GRAPH_SCHEMA_VERSION,
                run_id: "checkpoint".to_string(),
                sequence: 2,
                plan_revision: 1,
                state_revision: 1,
                kind: RunEventKind::NodeStarted,
                node_execution_id: Some(node.execution_id.clone()),
                payload: json!({}),
                created_at_ts: 20,
            },
        ];

        let stored = store
            .commit_checkpoint(
                CasWrite::update(updated.clone(), 1),
                CasWrite::create(node.clone()),
                Some(CasWrite::create(receipt.clone())),
                checkpoint_events.clone(),
            )
            .unwrap();

        assert_eq!(stored.revision, 2);
        assert_eq!(stored.value, updated);
        assert_eq!(
            store
                .get_node_execution("checkpoint", &node.execution_id)
                .unwrap()
                .unwrap(),
            Stored {
                value: node.clone(),
                revision: 1
            }
        );
        assert_eq!(
            store
                .get_effect("checkpoint", &receipt.effect_key)
                .unwrap()
                .unwrap()
                .value,
            receipt
        );
        assert_eq!(
            store.get_event("checkpoint", 1).unwrap().unwrap().value,
            checkpoint_events[0]
        );
        assert_eq!(
            store.get_event("checkpoint", 2).unwrap().unwrap().value,
            checkpoint_events[1]
        );

        let mut stale_run = stored.value;
        stale_run.next_event_seq = 4;
        stale_run.updated_at_ts = 30;
        let mut stale_node = node.clone();
        stale_node.status = NodeExecutionStatus::Succeeded;
        stale_node.completed_at_ts = Some(30);
        let stale_event = RunEvent {
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: "checkpoint".to_string(),
            sequence: 3,
            plan_revision: 1,
            state_revision: 1,
            kind: RunEventKind::NodeSucceeded,
            node_execution_id: Some(node.execution_id.clone()),
            payload: json!({}),
            created_at_ts: 30,
        };

        let error = store
            .commit_checkpoint(
                CasWrite::update(stale_run, 1),
                CasWrite::update(stale_node, 1),
                None,
                vec![stale_event],
            )
            .unwrap_err();

        assert!(error.to_string().contains("revision conflict"));
        assert!(store.get_event("checkpoint", 3).unwrap().is_none());
        assert_eq!(
            store
                .get_node_execution("checkpoint", &node.execution_id)
                .unwrap()
                .unwrap()
                .revision,
            1
        );
    }

    #[test]
    fn run_only_transition_appends_contiguous_events_atomically() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("run-only");
        store.create_run(run.clone(), plan, event).unwrap();

        let mut suspended = run;
        suspended.status = GraphRunStatus::Suspended;
        suspended.next_event_seq = 3;
        suspended.updated_at_ts = 20;
        let events = vec![
            RunEvent {
                schema_version: GRAPH_SCHEMA_VERSION,
                run_id: "run-only".to_string(),
                sequence: 1,
                plan_revision: 1,
                state_revision: 0,
                kind: RunEventKind::NodeSuspended,
                node_execution_id: None,
                payload: json!({"reason": "approval"}),
                created_at_ts: 20,
            },
            RunEvent {
                schema_version: GRAPH_SCHEMA_VERSION,
                run_id: "run-only".to_string(),
                sequence: 2,
                plan_revision: 1,
                state_revision: 0,
                kind: RunEventKind::RunSuspended,
                node_execution_id: None,
                payload: json!({"reason": "approval"}),
                created_at_ts: 20,
            },
        ];

        let stored = store
            .commit_run_events(CasWrite::update(suspended.clone(), 1), events)
            .unwrap();

        assert_eq!(stored.revision, 2);
        assert_eq!(stored.value, suspended);
        assert_eq!(
            store
                .list_events("run-only", Some(0), 10)
                .unwrap()
                .into_iter()
                .map(|event| event.value.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(store.list_node_executions("run-only").unwrap().is_empty());
    }

    #[test]
    fn plan_creation_and_activation_share_one_atomic_batch() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("replan");
        store.create_run(run.clone(), plan, event).unwrap();

        let plan_v2 = PlanRevision {
            context_refs: Vec::new(),
            constraint_revision: 0,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: "replan".to_string(),
            revision: 2,
            parent_revision: Some(1),
            reason: PlanRevisionReason::Replan {
                failed_node_id: "start".to_string(),
                explanation: "try a safer route".to_string(),
            },
            graph: graph("graph-v2"),
            content_hash: "plan-v2".to_string(),
            created_at_ts: 20,
        };
        let mut replanned = run;
        replanned.active_plan_revision = 2;
        replanned.status = GraphRunStatus::Replanning;
        replanned.replan_count = 1;
        replanned.next_event_seq = 3;
        replanned.updated_at_ts = 20;
        let events = vec![
            RunEvent {
                schema_version: GRAPH_SCHEMA_VERSION,
                run_id: "replan".to_string(),
                sequence: 1,
                plan_revision: 2,
                state_revision: 0,
                kind: RunEventKind::Replanned,
                node_execution_id: None,
                payload: json!({}),
                created_at_ts: 20,
            },
            RunEvent {
                schema_version: GRAPH_SCHEMA_VERSION,
                run_id: "replan".to_string(),
                sequence: 2,
                plan_revision: 2,
                state_revision: 0,
                kind: RunEventKind::PlanActivated,
                node_execution_id: None,
                payload: json!({}),
                created_at_ts: 20,
            },
        ];

        let stored = store
            .create_plan_and_activate(
                CasWrite::update(replanned.clone(), 1),
                plan_v2.clone(),
                events,
            )
            .unwrap();

        assert_eq!(stored.revision, 2);
        assert_eq!(stored.value, replanned);
        assert_eq!(store.list_plans("replan").unwrap().len(), 2);
        assert_eq!(store.get_plan("replan", 2).unwrap().unwrap().value, plan_v2);
    }

    fn candidate(candidate_id: &str, revision: u64) -> TemplateCandidate {
        TemplateCandidate {
            origin_template: None,
            schema_version: GRAPH_SCHEMA_VERSION,
            candidate_id: candidate_id.to_string(),
            revision,
            status: TemplateCandidateStatus::Draft,
            origin_run_ids: vec!["run-1".to_string()],
            proposed_graph: graph("candidate-graph"),
            intent: "test".to_string(),
            input_schema: json!({}),
            state_schema: json!({}),
            output_schema: json!({}),
            tool_schema_hashes: BTreeMap::new(),
            validation_reports: Vec::new(),
            created_at_ts: 10,
            updated_at_ts: 10 + revision,
        }
    }

    fn template_version(template_id: &str, version: u64) -> WorkflowTemplateVersion {
        WorkflowTemplateVersion {
            origin_template: None,
            validation_reports: Vec::new(),
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: template_id.to_string(),
            version,
            name: "Template".to_string(),
            description: "Description".to_string(),
            intent: "test".to_string(),
            input_schema: json!({}),
            state_schema: json!({}),
            output_schema: json!({}),
            graph: graph("template-graph"),
            tool_schema_hashes: BTreeMap::new(),
            origin_candidate_id: "candidate-1".to_string(),
            origin_run_ids: vec!["run-1".to_string()],
            content_hash: format!("hash-{version}"),
            created_at_ts: 10,
            published_at_ts: 11,
        }
    }

    #[test]
    fn candidate_template_and_alias_records_enforce_revision_rules() {
        let (_tmp, store) = setup();

        let created_candidate = store
            .put_candidate(CasWrite::create(candidate("candidate/one", 1)))
            .unwrap();
        assert_eq!(created_candidate.revision, 1);
        let updated_candidate = store
            .put_candidate(CasWrite::update(candidate("candidate/one", 2), 1))
            .unwrap();
        assert_eq!(updated_candidate.revision, 2);
        assert!(store
            .put_candidate(CasWrite::update(candidate("candidate/one", 2), 1))
            .unwrap_err()
            .to_string()
            .contains("revision conflict"));
        assert_eq!(store.list_candidates(10).unwrap().len(), 1);

        let version = template_version("template/one", 1);
        store.create_template_version(version.clone()).unwrap();
        let mut replacement = version.clone();
        replacement.description = "Changed".to_string();
        assert!(store.create_template_version(replacement).is_err());
        assert_eq!(
            store
                .get_template_version("template/one", 1)
                .unwrap()
                .unwrap()
                .value,
            version
        );

        let alias = TemplateAlias {
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: "template/one".to_string(),
            active_version: Some(1),
            disabled_versions: Vec::new(),
            revision: 1,
            updated_at_ts: 20,
        };
        let created_alias = store.put_alias(CasWrite::create(alias.clone())).unwrap();
        assert_eq!(created_alias.revision, 1);
        let mut alias_v2 = alias;
        alias_v2.active_version = None;
        alias_v2.revision = 2;
        alias_v2.updated_at_ts = 30;
        let updated_alias = store
            .put_alias(CasWrite::update(alias_v2.clone(), 1))
            .unwrap();
        assert_eq!(updated_alias.revision, 2);
        assert!(store
            .put_alias(CasWrite::update(alias_v2, 1))
            .unwrap_err()
            .to_string()
            .contains("revision conflict"));

        store.delete_alias("template/one", 2).unwrap();
        store.delete_candidate("candidate/one", 2).unwrap();
        assert!(store.get_alias("template/one").unwrap().is_none());
        assert!(store.get_candidate("candidate/one").unwrap().is_none());
    }

    #[test]
    fn stale_candidate_cas_cannot_leave_an_orphan_template_version() {
        let (_tmp, store) = setup();
        let original = candidate("candidate-1", 1);
        store
            .put_candidate(CasWrite::create(original.clone()))
            .unwrap();

        let mut current = original.clone();
        current.revision = 2;
        current.status = TemplateCandidateStatus::Validated;
        current.updated_at_ts = 20;
        store
            .put_candidate(CasWrite::update(current.clone(), 1))
            .unwrap();

        let mut stale_promotion = original;
        stale_promotion.revision = 2;
        stale_promotion.status = TemplateCandidateStatus::Promoted;
        stale_promotion.updated_at_ts = 21;
        let version = template_version("template-one", 1);

        let error = store
            .promote_candidate(CasWrite::update(stale_promotion, 1), version)
            .unwrap_err();

        assert!(error.to_string().contains("revision conflict"));
        assert!(store
            .get_template_version("template-one", 1)
            .unwrap()
            .is_none());
        let persisted = store.get_candidate("candidate-1").unwrap().unwrap();
        assert_eq!(persisted.revision, 2);
        assert_eq!(persisted.value, current);
    }

    #[test]
    fn competing_template_version_cannot_promote_the_losing_candidate() {
        let (_tmp, store) = setup();
        let first = candidate("candidate-1", 1);
        let second = candidate("candidate-2", 1);
        store
            .put_candidate(CasWrite::create(first.clone()))
            .unwrap();
        store
            .put_candidate(CasWrite::create(second.clone()))
            .unwrap();

        let mut first_promoted = first;
        first_promoted.revision = 2;
        first_promoted.status = TemplateCandidateStatus::Promoted;
        let first_version = template_version("shared-template", 1);
        store
            .promote_candidate(
                CasWrite::update(first_promoted.clone(), 1),
                first_version.clone(),
            )
            .unwrap();

        let mut second_promoted = second.clone();
        second_promoted.revision = 2;
        second_promoted.status = TemplateCandidateStatus::Promoted;
        let mut competing_version = template_version("shared-template", 1);
        competing_version.origin_candidate_id = second.candidate_id.clone();
        competing_version.origin_run_ids = second.origin_run_ids.clone();

        let error = store
            .promote_candidate(CasWrite::update(second_promoted, 1), competing_version)
            .unwrap_err();

        assert!(error.to_string().contains("revision conflict"));
        let persisted_second = store.get_candidate("candidate-2").unwrap().unwrap();
        assert_eq!(persisted_second.revision, 1);
        assert_eq!(persisted_second.value, second);
        assert_eq!(
            store
                .get_template_version("shared-template", 1)
                .unwrap()
                .unwrap()
                .value,
            first_version
        );
        assert_eq!(
            store
                .list_template_versions("shared-template")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn encoded_id_segments_keep_run_prefixes_isolated() {
        let (_tmp, store) = setup();
        for run_id in ["a", "a/b"] {
            let (run, plan, event) = initial_records(run_id);
            store.create_run(run, plan, event).unwrap();
        }

        assert_eq!(store.list_events("a", None, 10).unwrap().len(), 1);
        assert_eq!(store.list_events("a/b", None, 10).unwrap().len(), 1);
    }

    #[test]
    fn event_pagination_is_sequence_ordered_and_exclusive() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("events");
        store.create_run(run.clone(), plan, event).unwrap();

        let mut run_v2 = run.clone();
        run_v2.status = GraphRunStatus::Running;
        run_v2.running_node_id = Some("start".to_string());
        run_v2.next_event_seq = 2;
        run_v2.updated_at_ts = 20;
        let node = running_node("events");
        store
            .commit_checkpoint(
                CasWrite::update(run_v2.clone(), 1),
                CasWrite::create(node.clone()),
                None,
                vec![RunEvent {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    run_id: "events".to_string(),
                    sequence: 1,
                    plan_revision: 1,
                    state_revision: 0,
                    kind: RunEventKind::NodeStarted,
                    node_execution_id: Some(node.execution_id.clone()),
                    payload: json!({}),
                    created_at_ts: 20,
                }],
            )
            .unwrap();

        run_v2.next_event_seq = 3;
        run_v2.running_node_id = None;
        run_v2.status = GraphRunStatus::Completed;
        run_v2.completed_at_ts = Some(30);
        run_v2.updated_at_ts = 30;
        let mut completed_node = node;
        completed_node.status = NodeExecutionStatus::Succeeded;
        completed_node.completed_at_ts = Some(30);
        store
            .commit_checkpoint(
                CasWrite::update(run_v2, 2),
                CasWrite::update(completed_node.clone(), 1),
                None,
                vec![RunEvent {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    run_id: "events".to_string(),
                    sequence: 2,
                    plan_revision: 1,
                    state_revision: 0,
                    kind: RunEventKind::NodeSucceeded,
                    node_execution_id: Some(completed_node.execution_id),
                    payload: json!({}),
                    created_at_ts: 30,
                }],
            )
            .unwrap();

        let events = store.list_events("events", Some(0), 1).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].value.sequence, 1);
    }

    #[test]
    fn checkpoint_rejects_effect_with_mismatched_lineage_before_writing() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("lineage");
        store.create_run(run.clone(), plan, event).unwrap();

        let mut updated = run;
        updated.next_event_seq = 2;
        updated.updated_at_ts = 20;
        let node = running_node("lineage");
        let mut receipt = effect("other-run");
        receipt.effect_key = node.effect_key.clone().unwrap();
        let error = store
            .commit_checkpoint(
                CasWrite::update(updated, 1),
                CasWrite::create(node.clone()),
                Some(CasWrite::create(receipt)),
                vec![RunEvent {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    run_id: "lineage".to_string(),
                    sequence: 1,
                    plan_revision: 1,
                    state_revision: 0,
                    kind: RunEventKind::EffectPrepared,
                    node_execution_id: Some(node.execution_id),
                    payload: json!({}),
                    created_at_ts: 20,
                }],
            )
            .unwrap_err();

        assert!(error.to_string().contains("lineage"));
        assert!(store.list_node_executions("lineage").unwrap().is_empty());
        assert!(store.list_effects("lineage").unwrap().is_empty());
        assert!(store.get_event("lineage", 1).unwrap().is_none());
    }

    #[test]
    fn immutable_run_metadata_cannot_change_during_checkpoint() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("immutable");
        store.create_run(run.clone(), plan, event).unwrap();

        let mut updated = run;
        updated.template = Some(TemplateRef {
            template_id: "new-template".to_string(),
            version: 1,
        });
        updated.next_event_seq = 2;
        let node = running_node("immutable");
        let error = store
            .commit_checkpoint(
                CasWrite::update(updated, 1),
                CasWrite::create(node.clone()),
                None,
                vec![RunEvent {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    run_id: "immutable".to_string(),
                    sequence: 1,
                    plan_revision: 1,
                    state_revision: 0,
                    kind: RunEventKind::NodeStarted,
                    node_execution_id: Some(node.execution_id),
                    payload: json!({}),
                    created_at_ts: 20,
                }],
            )
            .unwrap_err();

        assert!(error.to_string().contains("immutable graph run metadata"));
    }
}
