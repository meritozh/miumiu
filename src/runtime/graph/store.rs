//! The work authority alone may commit a child graph. The journal owns the
//! graph schema and atomically persisted execution records.
use super::model::{GraphRun, PlanRevision, RunEvent};
use crate::runtime::store::RuntimeStore;
use plugin_graph::store::GraphJournal;
pub use plugin_graph::store::{CasWrite, Stored, GRAPH_STATE_NAMESPACE};
use std::sync::Arc;

#[derive(Clone)]
pub struct GraphStore {
    store: Arc<RuntimeStore>,
    journal: GraphJournal,
}
impl std::ops::Deref for GraphStore {
    type Target = GraphJournal;
    fn deref(&self) -> &GraphJournal {
        &self.journal
    }
}
impl GraphStore {
    pub fn new(store: Arc<RuntimeStore>) -> Self {
        let journal = GraphJournal::new(store.shared_state());
        Self { store, journal }
    }
    pub(crate) fn belongs_to(&self, runtime: &Arc<RuntimeStore>) -> bool {
        Arc::ptr_eq(&self.store, runtime)
    }
    pub(crate) fn insert_run(
        &self,
        run: GraphRun,
        plan: PlanRevision,
        event: RunEvent,
    ) -> anyhow::Result<Stored<GraphRun>> {
        anyhow::ensure!(run.work_owner.is_some(), "expected a work-owned graph");
        let mut writes = self
            .journal
            .initial_batch(&run, &plan, &event)?
            .into_iter()
            .map(|m| mmdb::NamespacedStateMutation::new(GRAPH_STATE_NAMESPACE, m))
            .collect::<Vec<_>>();
        let state = self.store.state();
        writes.extend(crate::work::graph_format_fence(state)?);
        state.apply_namespaced(writes)?;
        Ok(Stored {
            value: run,
            revision: 1,
        })
    }
}
