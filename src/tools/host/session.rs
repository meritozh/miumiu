//! Registry changes affect live dispatch. The kernel freezes definitions at
//! open and intersects them with these live offers on subsequent calls.
use super::SnapshotHost;
use crate::{
    kernel::ports::{Invocation, ToolHost, ToolOffer},
    tools::{
        implementations::{delegate, file_tools::file_tools, shell_tools::shell_tool},
        registry::{ToolRegistration, ToolRegistry},
        sandbox::Sandbox,
        types::Tool,
    },
};
use anyhow::ensure;
use miumiu_core::{
    decide::Completion,
    entry::Execution,
    profiles::ORCHESTRATION_DELEGATE,
    session::{SessionKind, SessionSpec},
    FeatureScopeId,
};
use std::{
    collections::VecDeque,
    os::unix::fs::MetadataExt,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

// Each cached workspace can retain an open directory and extension handlers.
const MAX_SNAPSHOTS: usize = 32;

pub struct SessionToolHost {
    registry: Arc<ToolRegistry>,
    policy: Arc<Sandbox>,
    _registrations: Vec<ToolRegistration>,
    cache: Mutex<VecDeque<Arc<SnapshotHost>>>,
}

impl SessionToolHost {
    pub(crate) fn new(
        registry: Arc<ToolRegistry>,
        policy: Arc<Sandbox>,
        shared: Vec<Tool>,
    ) -> anyhow::Result<Self> {
        let registrations = workspace_tools(&policy)
            .into_iter()
            .chain(shared)
            .map(|tool| registry.register_scoped(FeatureScopeId::GLOBAL, tool))
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            registry,
            policy,
            _registrations: registrations,
            cache: Mutex::default(),
        })
    }

    fn binding(&self, session: &SessionSpec) -> anyhow::Result<Arc<SnapshotHost>> {
        let cwd = &session.cwd;
        ensure!(
            cwd.canonicalize()? == *cwd && !self.policy.protects(cwd),
            "workspace must be canonical and outside protected directories"
        );
        let metadata = cwd.metadata()?;
        ensure!(metadata.is_dir(), "workspace is not a directory");
        let identity = (metadata.dev(), metadata.ino());
        let workspace_revision = format!("{}:{}", identity.0, identity.1);
        if let Some(host) = self.cached(session, &workspace_revision, self.registry.generation()) {
            return Ok(host);
        }

        // No cache lock during filesystem access, registry reads, or execution.
        let sandbox = self.policy.rebind(cwd.clone(), self.policy.limits())?;
        ensure!(
            sandbox.root() == cwd && sandbox.directory_identity()? == identity,
            "workspace changed during tool binding"
        );
        let mut tools = self
            .registry
            .snapshot(FeatureScopeId::GLOBAL, &session.features);
        for tool in workspace_tools(&sandbox) {
            tools.replace_if_present(tool);
        }
        let host = Arc::new(SnapshotHost {
            cwd: cwd.clone(),
            workspace_revision,
            tools,
        });
        let mut cache = self.cache.lock().expect("tool cache poisoned");
        cache.push_front(host.clone());
        cache.truncate(MAX_SNAPSHOTS);
        Ok(host)
    }

    fn cached(
        &self,
        session: &SessionSpec,
        workspace_revision: &str,
        generation: u64,
    ) -> Option<Arc<SnapshotHost>> {
        let mut cache = self.cache.lock().expect("tool cache poisoned");
        let index = cache.iter().position(|host| {
            host.cwd == session.cwd
                && host.workspace_revision == workspace_revision
                && host.tools.generation() == generation
                && host.tools.matches_features(&session.features)
        })?;
        let hit = cache.remove(index)?;
        cache.push_front(hit.clone());
        Some(hit)
    }
}

fn workspace_tools(sandbox: &Arc<Sandbox>) -> Vec<Tool> {
    let mut tools = file_tools(sandbox.clone());
    if sandbox.confines_processes() {
        tools.push(shell_tool(sandbox.clone()));
    }
    tools
}

#[async_trait::async_trait]
impl ToolHost for SessionToolHost {
    fn snapshot(&self, session: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>> {
        let host = self.binding(session)?;
        let mut offers = host.snapshot(session)?;
        // Only the tree actor can open a child. There is no delegate handler
        // in the registry for nested dispatch to reach.
        if !matches!(session.kind, SessionKind::Child { .. })
            && session.features.contains_feature_id(ORCHESTRATION_DELEGATE)
        {
            offers.push(ToolOffer {
                definition: delegate::definition(),
                effect: delegate::effect(),
                execution: Execution::Builtin,
                revision: host.workspace_revision.clone(),
            });
        }
        if session.disclose_memory {
            offers.extend(
                miumiu_core::memory::tools::definitions().map(|(definition, effect)| ToolOffer {
                    definition,
                    effect,
                    execution: Execution::Memory,
                    revision: host.workspace_revision.clone(),
                }),
            );
        }
        Ok(offers)
    }

    async fn invoke(&self, call: Invocation<'_>, stop: CancellationToken) -> Completion {
        let host = match self.binding(call.session) {
            Ok(host) => host,
            Err(error) => return Completion::Err(error.to_string()),
        };
        host.invoke(call, stop).await
    }
}
