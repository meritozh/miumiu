use super::*;
use miumiu_core::profiles::standard_snapshot;
use mmdb::CommitCursor;
use std::path::Path;

mod writer;

fn chat(cwd: &Path) -> OpenSession {
    OpenSession {
        agent: AgentRef::Builtin {
            route: "local".into(),
        },
        project: None,
        cwd: cwd.to_owned(),
        mode: EffectiveMode::default(),
        features: standard_snapshot(),
        model: Model {
            id: "mock-model".into(),
            reasoning_effort: None,
        },
        system: "Test instructions".into(),
        owner_card: None,
    }
}

fn empty_tools(cwd: &Path) -> Arc<dyn ToolHost> {
    use crate::tools::{host::SnapshotHost, registry::ToolRegistry};
    let snapshot = ToolRegistry::new().snapshot(Default::default(), &standard_snapshot());
    Arc::new(SnapshotHost::new(cwd.to_owned(), snapshot))
}

/// An I/O failure can land on either side of the durability boundary.
struct FaultStore {
    inner: mmdb::Store,
    fail: Box<dyn Fn(&[ChangeSet]) -> bool + Send + Sync>,
    after_write: bool,
}

impl Store for FaultStore {
    fn snapshot(&self) -> mmdb::ReadView {
        self.inner.snapshot()
    }

    fn commit_tree(&self, batch: &[ChangeSet]) -> Result<CommitCursor, StoreError> {
        if !(self.fail)(batch) {
            return self.inner.commit_tree(batch);
        }
        if self.after_write {
            self.inner.commit_tree(batch)?;
        }
        Err(StoreError::Io(std::io::Error::other(
            "injected store failure",
        )))
    }
}
