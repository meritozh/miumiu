use crate::llm::router::LlmRouter;
use crate::memory::system::RuntimeMemoryHandle;
use crate::runtime::graph::engine::{GraphEngine, GraphRunRequest};
use crate::runtime::graph::model::{
    EffectClass, GraphDefinition, GraphLimits, GraphNode, GraphRunStatus, NodeKind,
    RetryPolicy as GraphRetryPolicy, GRAPH_SCHEMA_VERSION,
};
use crate::tools::registry::ToolRegistry;
use crate::workflow::rhai_runtime::RhaiWorkflowEngine;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

pub mod event_sources;
pub mod rhai_runtime;

#[derive(Clone)]
pub struct WorkflowRunner {
    graph_engine: Arc<GraphEngine>,
    locks: Arc<std::sync::Mutex<HashSet<String>>>,
    rhai: Arc<RhaiWorkflowEngine>,
    rhai_scripts: Arc<Vec<rhai_runtime::RhaiScriptInfo>>,
    rhai_paths: Arc<Vec<String>>,
}

pub(crate) struct WorkflowRuntimeDependencies {
    pub registry: Arc<ToolRegistry>,
    pub router: Arc<LlmRouter>,
    pub graph_engine: Arc<GraphEngine>,
    pub memory: RuntimeMemoryHandle,
    pub context: Option<Arc<crate::runtime::context::ContextCoordinator>>,
    pub feature_scope: crate::features::FeatureScopeId,
    pub feature_snapshot: Arc<crate::features::FeatureSnapshot>,
}

impl WorkflowRunner {
    pub(crate) async fn load(
        paths: &[String],
        dependencies: WorkflowRuntimeDependencies,
    ) -> anyhow::Result<Self> {
        let WorkflowRuntimeDependencies {
            registry,
            router,
            graph_engine,
            memory,
            context,
            feature_scope,
            feature_snapshot,
        } = dependencies;

        let rhai = RhaiWorkflowEngine::new(
            memory,
            registry.clone(),
            router.clone(),
            feature_scope,
            feature_snapshot,
        );
        let rhai = Arc::new(match context {
            Some(context) => rhai.with_context(context),
            None => rhai,
        });
        let rhai_scripts = Arc::new(RhaiWorkflowEngine::list_scripts(paths));

        Ok(Self {
            graph_engine,
            locks: Arc::new(std::sync::Mutex::new(HashSet::new())),
            rhai,
            rhai_scripts,
            rhai_paths: Arc::new(paths.to_vec()),
        })
    }

    /// List discovered Rhai workflow scripts.
    pub fn rhai_scripts(&self) -> &[rhai_runtime::RhaiScriptInfo] {
        &self.rhai_scripts
    }

    /// Execute a named Rhai workflow script.
    pub async fn run_rhai(&self, name: &str) -> anyhow::Result<serde_json::Value> {
        for path in self.rhai_paths.iter() {
            let dir = PathBuf::from(path);
            let script_path = dir.join(format!("{name}.rhai"));
            if script_path.exists() {
                let script = tokio::fs::read_to_string(&script_path).await?;
                return self.run_rhai_graph(&script, name).await;
            }
        }
        anyhow::bail!("rhai workflow not found: {name}")
    }

    /// Execute an inline Rhai script string.
    pub async fn run_rhai_inline(&self, script: &str) -> anyhow::Result<serde_json::Value> {
        self.run_rhai_graph(script, "inline").await
    }

    /// Access the underlying Rhai engine (for advanced use / testing).
    pub fn rhai_engine(&self) -> &Arc<RhaiWorkflowEngine> {
        &self.rhai
    }

    async fn run_rhai_graph(&self, script: &str, name: &str) -> anyhow::Result<serde_json::Value> {
        // Rhai remains an opaque, non-idempotent node. Serialize admission
        // in-process, then consult durable graph history so a cancelled request
        // cannot start duplicate effects while the graph driver is active.
        let _lock_guard = WorkflowLockGuard::acquire(self.locks.clone(), format!("rhai:{name}"))?;
        let thread_id = format!("workflow:rhai:{name}");
        if let Some(unresolved) = self
            .graph_engine
            .store()
            .list_runs(usize::MAX)?
            .into_iter()
            .map(|stored| stored.value)
            .find(|run| {
                run.thread_id == thread_id && graph_workflow_status_is_unresolved(run.status)
            })
        {
            anyhow::bail!(
                "Rhai workflow '{name}' has unresolved durable graph run '{}' with status {:?}; \
                 resolve, resume, or cancel it before rerunning",
                unresolved.run_id,
                unresolved.status
            );
        }

        let graph = rhai_compatibility_graph(name, script);
        let created = self
            .graph_engine
            .create_run(GraphRunRequest::new(
                thread_id,
                graph,
                json!({"name": name}),
            ))
            .await?;
        let run = self.graph_engine.run_to_completion(&created.run_id).await?;
        if run.status != GraphRunStatus::Completed {
            anyhow::bail!(
                "Rhai workflow graph {} stopped with status {:?}: {}",
                run.run_id,
                run.status,
                run.error.as_deref().unwrap_or("no error detail")
            );
        }
        Ok(run
            .state
            .pointer("/nodes/rhai")
            .cloned()
            .unwrap_or(Value::Null))
    }
}

fn rhai_compatibility_graph(name: &str, script: &str) -> GraphDefinition {
    let limits = GraphLimits {
        max_replans: 0,
        ..GraphLimits::default()
    };
    GraphDefinition {
        schema_version: GRAPH_SCHEMA_VERSION,
        graph_id: format!("rhai:{name}"),
        entry_node_id: "rhai".to_string(),
        terminal_node_ids: vec!["rhai".to_string()],
        nodes: vec![GraphNode {
            node_id: "rhai".to_string(),
            kind: NodeKind::OpaqueLegacy {
                adapter: "rhai".to_string(),
                config: json!({
                    "name": name,
                    "script": script,
                }),
            },
            effect_class: EffectClass::NonIdempotentWrite,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: GraphRetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        }],
        edges: Vec::new(),
        limits,
    }
}

fn graph_workflow_status_is_unresolved(status: GraphRunStatus) -> bool {
    matches!(
        status,
        GraphRunStatus::Planned
            | GraphRunStatus::Running
            | GraphRunStatus::Suspended
            | GraphRunStatus::Replanning
            | GraphRunStatus::EffectUnknown
    )
}

struct WorkflowLockGuard {
    locks: Arc<std::sync::Mutex<HashSet<String>>>,
    id: String,
}

impl WorkflowLockGuard {
    fn acquire(locks: Arc<std::sync::Mutex<HashSet<String>>>, id: String) -> anyhow::Result<Self> {
        {
            let mut set = locks.lock().unwrap_or_else(|e| e.into_inner());
            if !set.insert(id.clone()) {
                anyhow::bail!("workflow {id} is already running");
            }
        }
        Ok(Self { locks, id })
    }
}

impl Drop for WorkflowLockGuard {
    fn drop(&mut self) {
        let mut set = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use tokio::sync::Notify;

    use crate::llm::registry::Registry;
    use crate::llm::types::LlmConfig;
    use crate::runtime::graph::executor::{
        GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
    };
    use crate::runtime::graph::store::GraphStore;
    use crate::runtime::store::RuntimeStore;
    use mmdb::native_memory::MemoryDatabase;

    #[test]
    fn durable_graph_statuses_that_require_operator_or_driver_progress_block_rhai_reruns() {
        for status in [
            GraphRunStatus::Planned,
            GraphRunStatus::Running,
            GraphRunStatus::Suspended,
            GraphRunStatus::Replanning,
            GraphRunStatus::EffectUnknown,
        ] {
            assert!(
                graph_workflow_status_is_unresolved(status),
                "{status:?} should block a Rhai rerun"
            );
        }
        for status in [
            GraphRunStatus::Completed,
            GraphRunStatus::Failed,
            GraphRunStatus::Cancelled,
        ] {
            assert!(
                !graph_workflow_status_is_unresolved(status),
                "{status:?} should not block a Rhai rerun"
            );
        }
    }

    #[tokio::test]
    async fn effect_unknown_rhai_graph_blocks_a_second_manual_run() {
        let (_temp, _store, runner) = test_runner(FakeExecutorMode::EffectUnknown).await;

        let first_error = runner.run_rhai_inline("42").await.unwrap_err();
        assert!(first_error.to_string().contains("EffectUnknown"));

        let second_error = runner.run_rhai_inline("42").await.unwrap_err();
        let message = second_error.to_string();
        assert!(message.contains("unresolved durable graph run"));
        assert!(message.contains("EffectUnknown"));

        let runs = runner.graph_engine.store().list_runs(usize::MAX).unwrap();
        assert_eq!(runs.len(), 1, "the blocked rerun must not create a graph");
    }

    #[tokio::test]
    async fn suspended_rhai_graph_blocks_a_scheduled_or_manual_rerun() {
        let (_temp, _store, runner) = test_runner(FakeExecutorMode::Succeed).await;
        let name = "paused";
        let created = runner
            .graph_engine
            .create_run(GraphRunRequest::new(
                format!("workflow:rhai:{name}"),
                rhai_compatibility_graph(name, "42"),
                json!({"name": name}),
            ))
            .await
            .unwrap();
        runner
            .graph_engine
            .suspend(&created.run_id, json!({"reason": "test"}))
            .await
            .unwrap();

        let error = runner.run_rhai_graph("42", name).await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("unresolved durable graph run"));
        assert!(message.contains("Suspended"));
        assert_eq!(
            runner
                .graph_engine
                .store()
                .list_runs(usize::MAX)
                .unwrap()
                .len(),
            1
        );

        runner.graph_engine.cancel(&created.run_id).await.unwrap();
    }

    #[tokio::test]
    async fn running_rhai_graph_blocks_rerun_after_request_cancellation() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let executor = Arc::new(BlockingGraphExecutor {
            started: started.clone(),
            release: release.clone(),
        });
        let (_temp, _store, runner) = test_runner_with_executor(executor).await;

        let first_runner = runner.clone();
        let first = tokio::spawn(async move { first_runner.run_rhai_inline("42").await });
        started.notified().await;
        first.abort();
        let _ = first.await;

        let error = runner.run_rhai_inline("42").await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("unresolved durable graph run"));
        assert!(message.contains("Running"));
        assert_eq!(
            runner
                .graph_engine
                .store()
                .list_runs(usize::MAX)
                .unwrap()
                .len(),
            1,
            "the durable running graph must prevent duplicate effects"
        );

        release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            runner.graph_engine.wait_for_idle_drivers(),
        )
        .await
        .expect("runtime-owned graph driver should finish after release");
    }

    #[derive(Clone, Copy)]
    enum FakeExecutorMode {
        Succeed,
        EffectUnknown,
    }

    struct FakeGraphExecutor {
        mode: FakeExecutorMode,
    }

    #[async_trait]
    impl GraphNodeExecutor for FakeGraphExecutor {
        async fn execute(
            &self,
            request: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            match self.mode {
                FakeExecutorMode::Succeed => Ok(NodeExecutionOutput {
                    context_sources: Vec::new(),
                    output: json!({ "nodeId": request.node.node_id }),
                    external_receipt_id: None,
                }),
                FakeExecutorMode::EffectUnknown => Err(NodeExecutionFailure::effect_unknown(
                    "effect_unknown",
                    "uncertain write",
                )),
            }
        }
    }

    struct BlockingGraphExecutor {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl GraphNodeExecutor for BlockingGraphExecutor {
        async fn execute(
            &self,
            request: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(NodeExecutionOutput {
                context_sources: Vec::new(),
                output: json!({ "nodeId": request.node.node_id }),
                external_receipt_id: None,
            })
        }
    }

    async fn test_runner(
        mode: FakeExecutorMode,
    ) -> (tempfile::TempDir, Arc<RuntimeStore>, WorkflowRunner) {
        test_runner_with_executor(Arc::new(FakeGraphExecutor { mode })).await
    }

    async fn test_runner_with_executor(
        executor: Arc<dyn GraphNodeExecutor>,
    ) -> (tempfile::TempDir, Arc<RuntimeStore>, WorkflowRunner) {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(temp.path().join("store")).unwrap());
        let graph_engine = Arc::new(GraphEngine::new(GraphStore::new(store.clone()), executor));
        let registry = Arc::new(ToolRegistry::new());
        let llm_config = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::new(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        let llm_registry = Arc::new(Registry::build(Vec::new(), &llm_config).unwrap());
        let router = Arc::new(LlmRouter::new(llm_registry));
        let memory = crate::memory::system::AssistantMemory::bootstrap(
            Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap()),
            store.shared_state(),
        )
        .runtime;
        let runner = WorkflowRunner::load(
            &[],
            WorkflowRuntimeDependencies {
                registry,
                router,
                graph_engine,
                memory,
                context: None,
                feature_scope: crate::features::FeatureScopeId::GLOBAL,
                feature_snapshot: Arc::new(crate::features::standard_snapshot()),
            },
        )
        .await
        .unwrap();
        (temp, store, runner)
    }
}
