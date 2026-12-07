use std::sync::Arc;

use anyhow::{Context, Result};
use mmdb::{StateMutation, StateStore};
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::model::{
    EffectReceipt, GraphRun, NodeExecution, PlanRevision, RunEvent, TemplateAlias,
    TemplateCandidate, TemplateCandidateStatus, WorkflowTemplateVersion,
};
use crate::runtime::store::RuntimeStore;

pub const GRAPH_STATE_NAMESPACE: &str = "runtime.graph_v1";
const KEY_WIDTH_U32: usize = 10;
const KEY_WIDTH_U64: usize = 20;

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

/// Durable persistence and work-child coordination for execution graphs.
///
/// Every record uses one StateStore namespace so `StateStore::apply` updates the
/// run, node execution, optional effect receipt, and appended events atomically.
#[derive(Clone)]
pub struct GraphStore {
    runtime: Arc<RuntimeStore>,
    state: Arc<StateStore>,
}

impl GraphStore {
    pub fn new(runtime: Arc<RuntimeStore>) -> Self {
        let state = runtime.shared_state();
        Self { runtime, state }
    }

    pub(crate) fn belongs_to(&self, runtime: &Arc<RuntimeStore>) -> bool {
        Arc::ptr_eq(&self.runtime, runtime)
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
        let mutations = self.initial_batch(&run, &plan, &event)?;
        self.apply(mutations, "create graph run")?;
        Ok(Stored {
            value: run,
            revision: 1,
        })
    }

    /// Plan the initial CAS writes without publishing them. The work owner
    /// includes its schema fence in the same transaction for a child run.
    pub fn initial_batch(
        &self,
        run: &GraphRun,
        plan: &PlanRevision,
        event: &RunEvent,
    ) -> Result<Vec<StateMutation>> {
        require_non_empty("run_id", &run.run_id)?;
        require_non_empty("thread_id", &run.thread_id)?;
        anyhow::ensure!(plan.run_id == run.run_id, "initial plan run_id mismatch");
        anyhow::ensure!(event.run_id == run.run_id, "initial event run_id mismatch");
        let mut mutations = vec![
            put_mutation(run_key(&run.run_id), &run, 0)?,
            put_mutation(plan_key(&plan.run_id, plan.revision), &plan, 0)?,
            put_mutation(event_key(&event.run_id, event.sequence), &event, 0)?,
        ];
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
        }
        Ok(mutations)
    }

    /// Atomically persist one node checkpoint and append its immutable events.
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
        anyhow::ensure!(
            run.expected_revision > 0,
            "transition must update an existing graph run"
        );
        anyhow::ensure!(
            !events.is_empty(),
            "graph transition must append at least one run event"
        );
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
        append_event_mutations(&mut mutations, events)?;
        Ok(mutations)
    }

    /// Atomically update a run and append one or more events.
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
        append_event_mutations(&mut mutations, events)?;
        Ok(mutations)
    }

    /// Atomically insert an immutable plan revision and activate it on the run.
    pub fn create_plan_and_activate(
        &self,
        run: CasWrite<GraphRun>,
        plan: PlanRevision,
        events: Vec<RunEvent>,
    ) -> Result<Stored<GraphRun>> {
        anyhow::ensure!(
            run.expected_revision > 0,
            "transition must update an existing graph run"
        );
        anyhow::ensure!(
            plan.run_id == run.value.run_id && run.value.active_plan_revision == plan.revision,
            "plan revision does not match graph run"
        );
        anyhow::ensure!(
            !events.is_empty(),
            "graph transition must append at least one run event"
        );
        let mut mutations = vec![
            put_mutation(
                run_key(&run.value.run_id),
                &run.value,
                run.expected_revision,
            )?,
            put_mutation(plan_key(&plan.run_id, plan.revision), &plan, 0)?,
        ];
        append_event_mutations(&mut mutations, &events)?;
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

    pub fn get_plan(&self, run_id: &str, revision: u32) -> Result<Option<Stored<PlanRevision>>> {
        self.get(&plan_key(run_id, revision), "read graph plan revision")
    }

    #[cfg(test)]
    pub fn list_plans(&self, run_id: &str) -> Result<Vec<Stored<PlanRevision>>> {
        let mut plans = self.scan(&plan_prefix(run_id), usize::MAX, "list graph plan revisions")?;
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

    pub fn live_children(&self, parent: &str) -> Result<Vec<String>> {
        let prefix = format!("child-execution/{}/", encode_segment(parent)).into_bytes();
        let mut after = None;
        let mut ids = Vec::new();
        loop {
            let page = self.state.scan_page_after(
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
                        && !r.value.status.is_terminal()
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

    #[cfg(test)]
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
        anyhow::ensure!(
            candidate.expected_revision > 0,
            "candidate promotion requires a non-zero revision"
        );
        require_next_record_revision(
            "candidate",
            candidate.value.revision,
            candidate.expected_revision,
        )?;
        anyhow::ensure!(
            candidate.value.status == TemplateCandidateStatus::Promoted,
            "candidate promotion must persist Promoted status"
        );
        require_non_empty("template_id", &version.template_id)?;
        anyhow::ensure!(
            version.origin_candidate_id == candidate.value.candidate_id
                && version.origin_run_ids == candidate.value.origin_run_ids,
            "template version provenance does not match promoted candidate"
        );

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

    fn get<T: DeserializeOwned>(&self, key: &[u8], operation: &str) -> Result<Option<Stored<T>>> {
        self.state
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
        self.state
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
        self.state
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

fn require_non_empty(label: &str, value: &str) -> Result<()> {
    anyhow::ensure!(!value.is_empty(), "{label} must not be empty");
    Ok(())
}

fn require_next_record_revision(
    label: &str,
    value_revision: u64,
    expected_storage_revision: u64,
) -> Result<()> {
    let expected = expected_storage_revision
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("{label} revision overflow"))?;
    anyhow::ensure!(
        value_revision == expected,
        "{label} record revision {value_revision} must equal next storage revision {expected}"
    );
    Ok(())
}

fn run_key(run_id: &str) -> Vec<u8> {
    format!("run/{}", encode_segment(run_id)).into_bytes()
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
    use super::super::model::{
        CandidateTestRef, EffectClass, EffectReceiptStatus, GraphDefinition, GraphLimits,
        GraphNode, GraphRunStatus, NodeExecutionStatus, NodeKind, PlanRevisionReason, Predicate,
        RunEventKind, TemplateCandidateStatus, ValueBinding, GRAPH_SCHEMA_VERSION,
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
            feature_digest: miumiu_core::FeatureSnapshot::default().digest,
            tool_snapshot_digest: blake3::hash(b"[]").to_hex().to_string(),
            parent_run_id: None,
            parent_execution_id: None,
            template: None,
            candidate_test: None,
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
            constraint_revision: 0,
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

    fn running_node(run_id: &str) -> NodeExecution {
        NodeExecution {
            schema_version: GRAPH_SCHEMA_VERSION,
            execution_id: "exec/start/1".to_string(),
            run_id: run_id.to_string(),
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
    fn create_run_and_cas_duplicate_guard() {
        let (_tmp, store) = setup();
        let (mut run, plan, event) = initial_records("run/one");
        run.candidate_test = Some(CandidateTestRef {
            candidate_id: "candidate-one".to_string(),
            revision: 3,
            content_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_string(),
        });

        let created = store
            .create_run(run.clone(), plan.clone(), event.clone())
            .unwrap();
        assert_eq!(created.revision, 1);
        assert_eq!(created.value.candidate_test, run.candidate_test);
        assert_eq!(store.get_plan("run/one", 1).unwrap().unwrap().value, plan);
        assert_eq!(
            store.list_events("run/one", None, 10).unwrap()[0].value,
            event
        );
        assert_eq!(store.list_plans("run/one").unwrap().len(), 1);

        let err = store.create_run(run, plan, event).unwrap_err();
        assert!(err.to_string().contains("revision conflict"));
    }

    #[test]
    fn list_runs_and_indexes_children_by_parent_execution() {
        let (_tmp, store) = setup();
        for (run_id, updated_at_ts) in [("older", 20), ("newer", 30)] {
            let (mut run, plan, event) = initial_records(run_id);
            run.updated_at_ts = updated_at_ts;
            store.create_run(run, plan, event).unwrap();
        }
        let ids: Vec<_> = store
            .list_runs(10)
            .unwrap()
            .into_iter()
            .map(|r| r.value.run_id)
            .collect();
        assert_eq!(ids, vec!["newer", "older"]);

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
        let ids: Vec<_> = store
            .list_runs(10)
            .unwrap()
            .into_iter()
            .map(|r| r.value.run_id)
            .collect();
        assert_eq!(ids, vec!["older", "newer"]);

        for (run_id, parent_exec) in [
            ("child-a", "exec/parent/1"),
            ("child-b", "exec/parent/1"),
            ("child-c", "exec/parent/2"),
        ] {
            let (mut run, plan, event) = initial_records(run_id);
            run.parent_run_id = Some("parent".to_string());
            run.parent_execution_id = Some(parent_exec.to_string());
            store.create_run(run, plan, event).unwrap();
        }
        let mut first = store
            .list_child_run_ids_for_execution("parent", "exec/parent/1", 16)
            .unwrap();
        first.sort();
        assert_eq!(first, vec!["child-a", "child-b"]);
        assert_eq!(
            store
                .list_child_run_ids_for_execution("parent", "exec/parent/2", 16)
                .unwrap(),
            vec!["child-c"]
        );
        assert_eq!(
            store
                .list_child_run_ids_for_execution("parent", "exec/parent/1", 1)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn checkpoint_replan_and_prefix_isolation_preserve_atomicity() {
        let (_tmp, store) = setup();
        let (run, plan, event) = initial_records("checkpoint");
        store.create_run(run.clone(), plan, event).unwrap();

        let mut updated = run.clone();
        updated.status = GraphRunStatus::Running;
        updated.running_node_id = Some("start".to_string());
        updated.state_revision = 1;
        updated.next_event_seq = 2;
        let node = running_node("checkpoint");
        let receipt = effect("checkpoint");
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
        assert_eq!(
            store
                .get_effect("checkpoint", &receipt.effect_key)
                .unwrap()
                .unwrap()
                .value,
            receipt
        );

        let err = store
            .commit_checkpoint(
                CasWrite::update(updated, 1),
                CasWrite::update(node.clone(), 1),
                None,
                vec![RunEvent {
                    sequence: 2,
                    ..ev1
                }],
            )
            .unwrap_err();
        assert!(err.to_string().contains("revision conflict"));
        assert_eq!(store.list_events("checkpoint", Some(0), 10).unwrap().len(), 1);

        let mut replan_run = stored.value;
        replan_run.active_plan_revision = 2;
        replan_run.next_event_seq = 3;
        let plan_v2 = PlanRevision {
            context_refs: Vec::new(),
            constraint_revision: 0,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: "checkpoint".to_string(),
            revision: 2,
            parent_revision: Some(1),
            reason: PlanRevisionReason::Replan {
                failed_node_id: "start".to_string(),
                explanation: "retry".to_string(),
            },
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
        assert_eq!(
            store.get_plan("checkpoint", 2).unwrap().unwrap().value,
            plan_v2
        );
        assert_eq!(
            store
                .list_events("checkpoint", Some(0), 1)
                .unwrap()
                .into_iter()
                .map(|e| e.value.sequence)
                .collect::<Vec<_>>(),
            vec![1]
        );

        for run_id in ["a", "a/b"] {
            let (run, plan, event) = initial_records(run_id);
            store.create_run(run, plan, event).unwrap();
        }
        assert_eq!(store.list_events("a", None, 10).unwrap().len(), 1);
        assert_eq!(store.list_events("a/b", None, 10).unwrap().len(), 1);
    }

    #[test]
    fn candidate_template_and_promotion_cas_are_atomic() {
        fn candidate(id: &str, rev: u64) -> TemplateCandidate {
            TemplateCandidate {
                origin_template: None,
                schema_version: GRAPH_SCHEMA_VERSION,
                candidate_id: id.to_string(),
                revision: rev,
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
                updated_at_ts: 10 + rev,
            }
        }
        fn version(id: &str, candidate_id: &str) -> WorkflowTemplateVersion {
            WorkflowTemplateVersion {
                origin_template: None,
                validation_reports: Vec::new(),
                schema_version: GRAPH_SCHEMA_VERSION,
                template_id: id.to_string(),
                version: 1,
                name: "Template".to_string(),
                description: "Description".to_string(),
                intent: "test".to_string(),
                input_schema: json!({}),
                state_schema: json!({}),
                output_schema: json!({}),
                graph: graph("template-graph"),
                tool_schema_hashes: BTreeMap::new(),
                origin_candidate_id: candidate_id.to_string(),
                origin_run_ids: vec!["run-1".to_string()],
                content_hash: "hash-1".to_string(),
                created_at_ts: 10,
                published_at_ts: 11,
            }
        }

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
        let first_version = version("shared", "candidate-1");
        store
            .promote_candidate(CasWrite::update(first_promoted, 1), first_version.clone())
            .unwrap();

        let mut second_promoted = second.clone();
        second_promoted.revision = 2;
        second_promoted.status = TemplateCandidateStatus::Promoted;
        let err = store
            .promote_candidate(
                CasWrite::update(second_promoted, 1),
                version("shared", "candidate-2"),
            )
            .unwrap_err();
        assert!(err.to_string().contains("revision conflict"));
        assert_eq!(store.get_candidate("candidate-2").unwrap().unwrap().value, second);
        assert_eq!(
            store
                .get_template_version("shared", 1)
                .unwrap()
                .unwrap()
                .value,
            first_version
        );

        let alias = TemplateAlias {
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: "shared".to_string(),
            active_version: Some(1),
            disabled_versions: Vec::new(),
            revision: 1,
            updated_at_ts: 20,
        };
        store.put_alias(CasWrite::create(alias.clone())).unwrap();
        let mut stale = alias;
        stale.revision = 2;
        assert!(store
            .put_alias(CasWrite::update(stale.clone(), 1))
            .is_ok());
        assert!(store
            .put_alias(CasWrite::update(stale, 1))
            .unwrap_err()
            .to_string()
            .contains("revision conflict"));
    }
}
