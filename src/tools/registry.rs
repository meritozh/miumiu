//! Scoped tool registry with generation-safe reversible registrations.

use crate::features::{FeatureInstanceId, FeatureScopeId, FeatureSnapshot};
use crate::tools::types::{Tool, ToolInvocationContext, ToolOutcome, ToolResult};
use futures::FutureExt;
use std::collections::{BTreeMap, HashMap};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, RwLock, Weak};

#[derive(Debug, Clone)]
struct RegisteredTool {
    generation: u64,
    feature_instance: FeatureInstanceId,
    tool: Tool,
}

#[derive(Default)]
struct RegistryState {
    next_generation: u64,
    next_scope: u64,
    component_scopes: HashMap<u64, FeatureScopeId>,
    tools: HashMap<(FeatureScopeId, String), RegisteredTool>,
}

/// Owns the tool topology. Agents execute immutable snapshots rather than
/// looking up mutable global state at dispatch time.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    state: Arc<RwLock<RegistryState>>,
}

/// Unique ownership of one scoped tool registration.
///
/// Dropping an old registration cannot remove a newer replacement because the
/// generation must still match.
pub struct ToolRegistration {
    state: Weak<RwLock<RegistryState>>,
    scope: FeatureScopeId,
    name: String,
    generation: u64,
}

impl ToolRegistration {
    pub fn replace(&mut self, tool: Tool) -> anyhow::Result<()> {
        anyhow::ensure!(
            tool.name == self.name,
            "replacement tool name must remain `{}`",
            self.name
        );
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("tool registry is no longer available"))?;
        let mut state = state.write().unwrap_or_else(|error| error.into_inner());
        let key = (self.scope, self.name.clone());
        let Some(current) = state.tools.get(&key) else {
            anyhow::bail!("tool registration `{}` has been removed", self.name);
        };
        anyhow::ensure!(
            current.generation == self.generation,
            "tool registration `{}` has been superseded",
            self.name
        );
        let feature_instance = current.feature_instance.clone();
        state.next_generation = state.next_generation.saturating_add(1);
        self.generation = state.next_generation;
        state.tools.insert(
            key,
            RegisteredTool {
                generation: self.generation,
                feature_instance,
                tool,
            },
        );
        Ok(())
    }

    pub fn dispose(mut self) {
        self.remove();
        self.state = Weak::new();
    }

    fn remove(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = state.write().unwrap_or_else(|error| error.into_inner());
        let key = (self.scope, self.name.clone());
        if state
            .tools
            .get(&key)
            .is_some_and(|entry| entry.generation == self.generation)
        {
            state.tools.remove(&key);
            state.next_generation = state.next_generation.saturating_add(1);
        }
    }
}

impl Drop for ToolRegistration {
    fn drop(&mut self) {
        self.remove();
    }
}

/// One immutable tool topology used for a complete agent turn or graph run.
#[derive(Debug, Clone)]
pub struct ToolSetSnapshot {
    scope: FeatureScopeId,
    generation: u64,
    feature_digest: String,
    tools: Arc<BTreeMap<String, RegisteredTool>>,
    execution: Option<crate::runtime::execution::ExecutionHandle>,
    user_turn: Option<crate::runtime::context::UserTurnHandle>,
}

impl ToolSetSnapshot {
    /// A host grant may narrow the existing delegate operation for this
    /// request. Its feature instance and effect classification stay intact.
    pub(crate) fn bind_delegate(
        &mut self,
        granted: &Self,
        handler: Arc<dyn crate::tools::types::ToolHandler>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.scope == granted.scope && self.feature_digest == granted.feature_digest,
            "delegate scope changed"
        );
        let mut entry = granted
            .tools
            .get("delegate")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("delegate feature not granted"))?;
        entry.tool.handler = handler;
        entry.tool.description="Execute the child review authorized for this turn and return its report. The host supplies the exact task, profile and checkout.".into();
        entry.tool.input_schema =
            serde_json::json!({"type":"object","properties":{},"additionalProperties":false});
        Arc::make_mut(&mut self.tools).insert("delegate".into(), entry);
        Ok(())
    }
    pub(crate) fn execution(&self) -> Option<&crate::runtime::execution::ExecutionHandle> {
        self.execution.as_ref()
    }
    pub(crate) fn remove_tool(&mut self, name: &str) {
        Arc::make_mut(&mut self.tools).remove(name);
    }
    pub(crate) fn retain_names(&mut self, names: &std::collections::BTreeSet<String>) {
        Arc::make_mut(&mut self.tools).retain(|name, _| names.contains(name));
    }
    /// Narrow an existing Work source grant while retaining its feature instance,
    /// effect classification, and per-invocation execution authority.
    pub(crate) fn pin_work_read(mut self, source: Tool) -> anyhow::Result<Self> {
        use crate::tools::types::WorkToolRole;
        anyhow::ensure!(
            self.execution.is_some(),
            "pinned Work requires an owning execution"
        );
        let tools = Arc::make_mut(&mut self.tools);
        tools.retain(|name, _| {
            matches!(
                name.as_str(),
                "read_file"
                    | "context"
                    | "work_save_artifact"
                    | "work_report"
                    | "work_request_input"
            )
        });
        let read = tools
            .get_mut("read_file")
            .ok_or_else(|| anyhow::anyhow!("Work has no filesystem source grant"))?;
        anyhow::ensure!(
            source.name == read.tool.name
                && read.tool.feature == source.feature
                && read.tool.effect.work_role == Some(WorkToolRole::Source),
            "Work source grant mismatch"
        );
        read.tool.handler = source.handler;
        read.tool.description = source.description;
        read.tool.input_schema = source.input_schema;
        Ok(self)
    }
    pub(crate) fn for_controlled_work(mut self, read_only: bool) -> Self {
        use crate::tools::types::WorkToolRole;
        Arc::make_mut(&mut self.tools).retain(|name, entry| {
            matches!(
                entry.tool.effect.work_role,
                Some(WorkToolRole::Local | WorkToolRole::Source)
            ) || (!read_only
                && matches!(name.as_str(), "project_edit" | "project_write")
                && entry.tool.effect.work_role == Some(WorkToolRole::ExternalWrite))
        });
        self
    }

    pub(crate) fn for_child(
        &self,
        child: crate::runtime::execution::ExecutionHandle,
    ) -> anyhow::Result<Self> {
        let root = self
            .execution
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing root authority"))?;
        child.validate_root(root.run())?;
        let mut snapshot = self.clone();
        Arc::make_mut(&mut snapshot.tools).retain(|name, _| child.permits_tool(name));
        snapshot.execution = Some(child);
        snapshot.user_turn = None;
        Ok(snapshot)
    }
    pub(crate) fn for_graph_tool(&self, name: &str) -> anyhow::Result<Self> {
        let mut snapshot = self.clone();
        if let Some(execution) = &self.execution {
            snapshot.execution = Some(execution.for_node_tool(name)?);
            Arc::make_mut(&mut snapshot.tools).retain(|n, _| n == name);
        }
        Ok(snapshot)
    }
    pub fn scope(&self) -> FeatureScopeId {
        self.scope
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn feature_digest(&self) -> &str {
        &self.feature_digest
    }

    pub fn get(&self, name: &str) -> Option<Tool> {
        self.tools.get(name).map(|entry| entry.tool.clone())
    }

    /// The exact granted instance that contributed this tool. Derived action
    /// registrations must retain this identity, including custom instances.
    pub fn feature_instance(&self, name: &str) -> Option<&FeatureInstanceId> {
        self.tools.get(name).map(|entry| &entry.feature_instance)
    }

    pub fn list_tools(&self) -> Vec<Tool> {
        self.tools
            .values()
            .map(|entry| entry.tool.clone())
            .collect()
    }

    pub async fn execute(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<ToolResult> {
        self.execute_prepared(tool_name, input, context, None).await
    }

    pub(crate) async fn execute_prepared(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
        prepared: Option<&Arc<dyn crate::tools::types::ToolHandler>>,
    ) -> anyhow::Result<ToolResult> {
        if context.feature_scope != self.scope
            || context.feature_digest.as_deref() != Some(self.feature_digest.as_str())
        {
            return Ok(ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::RejectedBeforeDispatch,
                error: Some("tool snapshot belongs to a different feature scope".to_string()),
            });
        }
        let Some(tool) = self.tools.get(tool_name) else {
            return Ok(ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::RejectedBeforeDispatch,
                error: Some(format!(
                    "tool is not available in this feature scope: {tool_name}"
                )),
            });
        };
        if tool.tool.handler.requires_user_turn() {
            let authorization = match (&self.user_turn, &context.user_turn) {
                (Some(expected), Some(actual))
                    if expected.message_id() == actual.message_id()
                        && expected.run().run_id == actual.run().run_id
                        && context.tool_snapshot().is_none()
                        && context.graph.is_none()
                        && context.execution.is_none() =>
                {
                    actual.validate(self.scope, context.run.as_ref()).await
                }
                _ => Err(anyhow::anyhow!(
                    "tool requires an admitted root human turn; nested dispatch is forbidden"
                )),
            };
            if let Err(error) = authorization {
                return Ok(ToolResult {
                    context_sources: Vec::new(),
                    success: false,
                    output: serde_json::Value::Null,
                    outcome: ToolOutcome::RejectedBeforeDispatch,
                    error: Some(error.to_string()),
                });
            }
        }
        let admission = match (&self.execution, &context.execution, &context.run) {
            (Some(expected), Some(actual), Some(run)) if expected.same_authority(actual) => {
                expected.admit_tool(run, tool_name, input).await
            }
            (None, None, run)
                if !run.as_ref().is_some_and(|run| {
                    run.work.is_some() || run.kind == crate::runtime::run::RunKind::Work
                }) =>
            {
                Ok(())
            }
            _ => Err(anyhow::anyhow!(
                "work tool dispatch requires its owning execution authority"
            )),
        };
        if let Err(error) = admission {
            return Ok(ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::RejectedBeforeDispatch,
                error: Some(error.to_string()),
            });
        }
        if context.stopped()
            || crate::runtime::blocking::Attempt::current().is_some_and(|a| a.stop.is_cancelled())
        {
            return Ok(ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::RejectedBeforeDispatch,
                error: Some("attempt cancelled before dispatch".into()),
            });
        }
        let context = context.clone().with_tool_snapshot(self.clone());
        if let Some(handler) = prepared {
            let mut bound = tool.tool.clone();
            bound.handler = handler.clone();
            execute_tool(&bound, input, &context).await
        } else {
            execute_tool(&tool.tool, input, &context).await
        }
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn allocate_scope(&self) -> FeatureScopeId {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.next_scope = state
            .next_scope
            .checked_add(1)
            .expect("feature scope space exhausted");
        FeatureScopeId::new(state.next_scope)
    }

    /// Nucleus scope numbers are owner identities, not feature scope numbers.
    pub(crate) fn scope_for_component(&self, owner: u64) -> FeatureScopeId {
        if owner == 0 {
            return FeatureScopeId::GLOBAL;
        }
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(scope) = state.component_scopes.get(&owner) {
            return *scope;
        }
        state.next_scope = state
            .next_scope
            .checked_add(1)
            .expect("feature scope space exhausted");
        let scope = FeatureScopeId::new(state.next_scope);
        state.component_scopes.insert(owner, scope);
        scope
    }

    pub(crate) fn execution_snapshot(
        &self,
        execution: &crate::runtime::execution::ExecutionHandle,
    ) -> ToolSetSnapshot {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        let tools = state
            .tools
            .iter()
            .filter(|((scope, name), entry)| {
                *scope == execution.scope()
                    && !entry.tool.handler.requires_user_turn()
                    && execution.permits_tool(name)
                    && execution
                        .features()
                        .contains_instance(&entry.feature_instance, &entry.tool.feature)
            })
            .map(|((_, name), entry)| (name.clone(), entry.clone()))
            .collect();
        ToolSetSnapshot {
            scope: execution.scope(),
            generation: state.next_generation,
            feature_digest: execution.features().digest.clone(),
            tools: Arc::new(tools),
            execution: Some(execution.clone()),
            user_turn: None,
        }
    }

    pub fn register_scoped(
        &self,
        scope: FeatureScopeId,
        tool: Tool,
    ) -> anyhow::Result<ToolRegistration> {
        let feature_instance = FeatureInstanceId::new(tool.feature.as_str())?;
        self.register_scoped_for_instance(scope, feature_instance, tool)
    }

    pub fn register_scoped_for_instance(
        &self,
        scope: FeatureScopeId,
        feature_instance: FeatureInstanceId,
        tool: Tool,
    ) -> anyhow::Result<ToolRegistration> {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|error| error.into_inner());
        state.next_scope = state.next_scope.max(scope.get());
        let key = (scope, tool.name.clone());
        anyhow::ensure!(
            !state.tools.contains_key(&key),
            "tool `{}` is already registered in scope {}",
            tool.name,
            scope.get()
        );
        state.next_generation = state.next_generation.saturating_add(1);
        let generation = state.next_generation;
        state.tools.insert(
            key,
            RegisteredTool {
                generation,
                feature_instance,
                tool: tool.clone(),
            },
        );
        Ok(ToolRegistration {
            state: Arc::downgrade(&self.state),
            scope,
            name: tool.name,
            generation,
        })
    }

    pub fn replace_scoped(&self, scope: FeatureScopeId, tool: Tool) -> ToolRegistration {
        let feature_instance = FeatureInstanceId::new(tool.feature.as_str())
            .expect("a valid feature id is also a valid feature instance id");
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|error| error.into_inner());
        state.next_generation = state.next_generation.saturating_add(1);
        let generation = state.next_generation;
        let name = tool.name.clone();
        state.tools.insert(
            (scope, name.clone()),
            RegisteredTool {
                generation,
                feature_instance,
                tool,
            },
        );
        ToolRegistration {
            state: Arc::downgrade(&self.state),
            scope,
            name,
            generation,
        }
    }

    pub(crate) fn replace_scoped_set(
        &self,
        scope: FeatureScopeId,
        feature_instance: FeatureInstanceId,
        owned: &HashMap<String, ToolRegistration>,
        desired: BTreeMap<String, Tool>,
    ) -> anyhow::Result<HashMap<String, ToolRegistration>> {
        let registry = Arc::downgrade(&self.state);
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|error| error.into_inner());

        for (name, registration) in owned {
            anyhow::ensure!(
                Weak::ptr_eq(&registration.state, &registry)
                    && registration.scope == scope
                    && registration.name == *name,
                "tool registration `{name}` is not owned by this scoped registry set"
            );
            let key = (scope, name.clone());
            anyhow::ensure!(
                state
                    .tools
                    .get(&key)
                    .is_some_and(|entry| entry.generation == registration.generation),
                "tool registration `{name}` has been removed or superseded"
            );
        }

        for (name, tool) in &desired {
            anyhow::ensure!(
                tool.name == *name,
                "desired tool key `{name}` does not match tool name `{}`",
                tool.name
            );
            let key = (scope, name.clone());
            if let Some(current) = state.tools.get(&key) {
                anyhow::ensure!(
                    owned
                        .get(name)
                        .is_some_and(|registration| registration.generation == current.generation),
                    "tool `{name}` is already registered in scope {}",
                    scope.get()
                );
            }
        }

        state.next_generation = state.next_generation.saturating_add(1);
        let generation = state.next_generation;
        for name in owned.keys() {
            state.tools.remove(&(scope, name.clone()));
        }

        let mut registrations = HashMap::with_capacity(desired.len());
        for (name, tool) in desired {
            state.tools.insert(
                (scope, name.clone()),
                RegisteredTool {
                    generation,
                    feature_instance: feature_instance.clone(),
                    tool,
                },
            );
            registrations.insert(
                name.clone(),
                ToolRegistration {
                    state: registry.clone(),
                    scope,
                    name,
                    generation,
                },
            );
        }
        Ok(registrations)
    }

    pub fn snapshot(&self, scope: FeatureScopeId, features: &FeatureSnapshot) -> ToolSetSnapshot {
        self.snapshot_for_user(scope, features, None)
    }

    pub(crate) fn snapshot_for_user(
        &self,
        scope: FeatureScopeId,
        features: &FeatureSnapshot,
        user_turn: Option<&crate::runtime::context::UserTurnHandle>,
    ) -> ToolSetSnapshot {
        let user_turn = user_turn.filter(|h| h.is_live());
        let state = self.state.read().unwrap_or_else(|error| error.into_inner());
        let mut tools = BTreeMap::new();
        for ((entry_scope, name), entry) in &state.tools {
            if *entry_scope == FeatureScopeId::GLOBAL
                && (!entry.tool.handler.requires_user_turn() || user_turn.is_some())
                && features.contains_instance(&entry.feature_instance, &entry.tool.feature)
            {
                tools.insert(name.clone(), entry.clone());
            }
        }
        if scope != FeatureScopeId::GLOBAL {
            for ((entry_scope, name), entry) in &state.tools {
                if *entry_scope == scope
                    && (!entry.tool.handler.requires_user_turn() || user_turn.is_some())
                    && features.contains_instance(&entry.feature_instance, &entry.tool.feature)
                {
                    tools.insert(name.clone(), entry.clone());
                }
            }
        }
        ToolSetSnapshot {
            scope,
            generation: state.next_generation,
            feature_digest: features.digest.clone(),
            tools: Arc::new(tools),
            execution: None,
            user_turn: user_turn.cloned(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .next_generation
    }
}

async fn execute_tool(
    tool: &Tool,
    input: &serde_json::Value,
    context: &ToolInvocationContext,
) -> anyhow::Result<ToolResult> {
    let tool_name = tool.name.as_str();
    let handler_future = AssertUnwindSafe(tool.handler.execute_with_sources(input, context));
    match handler_future.catch_unwind().await {
        Ok(Ok(output)) => Ok(ToolResult {
            context_sources: output.sources,
            success: true,
            output: output.value,
            outcome: ToolOutcome::Succeeded,
            error: None,
        }),
        Ok(Err(error)) => Ok(ToolResult {
            context_sources: Vec::new(),
            success: false,
            output: serde_json::Value::Null,
            outcome: if error.is::<crate::tools::types::NoToolEffect>() {
                ToolOutcome::FailedNoEffect
            } else {
                ToolOutcome::dispatched_failure(tool.effect)
            },
            error: Some(error.to_string()),
        }),
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| {
                    payload
                        .downcast_ref::<&str>()
                        .map(|value| value.to_string())
                })
                .unwrap_or_else(|| "unknown panic".to_string());
            tracing::error!(tool = %tool_name, "tool handler panicked: {message}");
            Ok(ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::dispatched_failure(tool.effect),
                error: Some(format!("tool handler panicked: {message}")),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{
        FeatureId, FeatureInstance, FeatureInstanceId, FeatureProfile, WORKSPACE_READ,
    };
    use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolHandler};
    use serde_json::json;

    struct Echo;

    #[async_trait::async_trait]
    impl ToolHandler for Echo {
        async fn execute(
            &self,
            input: &serde_json::Value,
            _context: &ToolInvocationContext,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(input.clone())
        }
    }

    fn tool(name: &str) -> Tool {
        Tool {
            name: name.to_string(),
            description: "echo".to_string(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            feature: FeatureId::new(WORKSPACE_READ).unwrap(),
            effect: ToolEffectContract::read_only(),
            memory_exposure: MemoryExposureContract::none(),
            handler: Arc::new(Echo),
        }
    }

    #[tokio::test]
    async fn snapshots_are_scoped_and_immutable() {
        let registry = ToolRegistry::new();
        let local = FeatureScopeId::new(7);
        let _global = registry
            .register_scoped(FeatureScopeId::GLOBAL, tool("global"))
            .unwrap();
        let scoped = registry.register_scoped(local, tool("local")).unwrap();
        let features = crate::features::standard_snapshot();
        let before = registry.snapshot(local, &features);

        assert!(before.get("global").is_some());
        assert!(before.get("local").is_some());
        drop(scoped);
        let after = registry.snapshot(local, &features);
        assert!(after.get("local").is_none());
        assert!(before.get("local").is_some());
    }

    #[tokio::test]
    async fn snapshot_preserves_derived_sources_after_registration_is_disposed() {
        struct SourcedEcho(mmdb::context::RecordPin);

        #[async_trait::async_trait]
        impl ToolHandler for SourcedEcho {
            async fn execute(
                &self,
                _input: &serde_json::Value,
                _context: &ToolInvocationContext,
            ) -> anyhow::Result<serde_json::Value> {
                anyhow::bail!("dispatch must retain the derived-output contract")
            }

            async fn execute_with_sources(
                &self,
                input: &serde_json::Value,
                _context: &ToolInvocationContext,
            ) -> anyhow::Result<crate::tools::types::DerivedToolOutput> {
                Ok(crate::tools::types::DerivedToolOutput {
                    value: input.clone(),
                    sources: vec![self.0.clone()],
                })
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let database = Arc::new(
            mmdb::native_memory::MemoryDatabase::create_context(temp.path().join("context"))
                .unwrap(),
        );
        let runtime = Arc::new(
            crate::runtime::store::RuntimeStore::open(temp.path().join("runtime")).unwrap(),
        );
        let context = crate::runtime::context::ContextCoordinator::new(database, runtime).unwrap();
        let features = crate::features::standard_snapshot();
        let run = crate::runtime::run::RunContext::chat("snapshot-source", &features);
        let source = context
            .append(
                &run,
                "source".into(),
                mmdb::context::HistoryKind::Notice,
                json!({"text": "original evidence"}),
            )
            .await
            .unwrap();
        let registry = ToolRegistry::new();
        let scope = FeatureScopeId::new(7);
        let mut definition = tool("sourced");
        definition.handler = Arc::new(SourcedEcho(source.pin.clone()));
        let registration = registry.register_scoped(scope, definition).unwrap();
        let snapshot = registry.snapshot(scope, &features);
        registration.dispose();
        assert!(registry.snapshot(scope, &features).get("sourced").is_none());

        let result = snapshot
            .execute(
                "sourced",
                &json!({"copied": "original evidence"}),
                &ToolInvocationContext::new(scope, &features).with_run(run),
            )
            .await
            .unwrap();
        assert_eq!(result.outcome, ToolOutcome::Succeeded);
        assert_eq!(result.output, json!({"copied": "original evidence"}));
        assert_eq!(result.context_sources, vec![source.pin]);
    }

    #[tokio::test]
    async fn snapshot_execution_rejects_scope_and_digest_mismatch() {
        let registry = ToolRegistry::new();
        let scope = FeatureScopeId::new(7);
        let _registration = registry
            .register_scoped(FeatureScopeId::GLOBAL, tool("read"))
            .unwrap();
        let features = crate::features::standard_snapshot();
        let snapshot = registry.snapshot(scope, &features);

        let wrong_scope = snapshot
            .execute(
                "read",
                &json!({}),
                &ToolInvocationContext::new(FeatureScopeId::GLOBAL, &features),
            )
            .await
            .unwrap();
        assert_eq!(wrong_scope.outcome, ToolOutcome::RejectedBeforeDispatch);

        let wrong_features = FeatureSnapshot::default();
        let wrong_digest = snapshot
            .execute(
                "read",
                &json!({}),
                &ToolInvocationContext::new(scope, &wrong_features),
            )
            .await
            .unwrap();
        assert_eq!(wrong_digest.outcome, ToolOutcome::RejectedBeforeDispatch);
    }

    #[tokio::test]
    async fn nested_dispatch_retains_the_invoking_feature_scope() {
        struct Forward;

        #[async_trait::async_trait]
        impl ToolHandler for Forward {
            async fn execute(
                &self,
                input: &serde_json::Value,
                context: &ToolInvocationContext,
            ) -> anyhow::Result<serde_json::Value> {
                let snapshot = context.tool_snapshot().ok_or_else(|| {
                    anyhow::anyhow!("nested execution requires a scoped dispatch")
                })?;
                let nested = snapshot.execute("write", input, context).await?;
                Ok(json!({"outcome": nested.outcome, "success": nested.success}))
            }
        }

        let registry = ToolRegistry::new();
        let scope = FeatureScopeId::new(7);
        let mut wrapper = tool("forward");
        wrapper.handler = Arc::new(Forward);
        let _wrapper = registry.register_scoped(scope, wrapper).unwrap();
        let mut write = tool("write");
        write.feature = FeatureId::new(crate::features::WORKSPACE_WRITE).unwrap();
        let write_registration = registry.register_scoped(scope, write).unwrap();
        let parent = crate::features::standard_snapshot();
        let child = parent.attenuate("read-worker", &[WORKSPACE_READ]).unwrap();
        let invocation = ToolInvocationContext::new(scope, &child);
        assert!(invocation.tool_snapshot().is_none());
        let parent_snapshot = registry.snapshot(scope, &parent);
        let child_snapshot = registry.snapshot(scope, &child);
        assert!(parent_snapshot.get("write").is_some());
        assert!(child_snapshot.get("write").is_none());
        drop(write_registration);
        assert!(registry.snapshot(scope, &parent).get("write").is_none());

        // A wrapper must inherit the outer dispatch's captured handler even
        // when a later registry refresh no longer exposes the underlying tool.
        let allowed = parent_snapshot
            .execute(
                "forward",
                &json!({}),
                &ToolInvocationContext::new(scope, &parent),
            )
            .await
            .unwrap();
        assert_eq!(allowed.outcome, ToolOutcome::Succeeded);
        assert_eq!(
            allowed.output,
            json!({"outcome": ToolOutcome::Succeeded, "success": true})
        );

        let result = child_snapshot
            .execute("forward", &json!({}), &invocation)
            .await
            .unwrap();
        assert_eq!(result.outcome, ToolOutcome::Succeeded);
        assert_eq!(
            result.output,
            json!({"outcome": ToolOutcome::RejectedBeforeDispatch, "success": false})
        );
    }

    #[test]
    fn snapshot_visibility_is_bound_to_an_exact_feature_instance() {
        let registry = ToolRegistry::new();
        let scope = FeatureScopeId::new(7);
        let _primary = registry
            .register_scoped_for_instance(
                scope,
                FeatureInstanceId::new("workspace-primary").unwrap(),
                tool("primary"),
            )
            .unwrap();
        let _secret = registry
            .register_scoped_for_instance(
                scope,
                FeatureInstanceId::new("workspace-secret").unwrap(),
                tool("secret"),
            )
            .unwrap();
        let features = FeatureProfile {
            id: "worker".to_string(),
            revision: 1,
            features: vec![FeatureInstance {
                id: FeatureInstanceId::new("workspace-primary").unwrap(),
                feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                config: serde_json::Value::Null,
            }],
        }
        .snapshot()
        .unwrap();

        let snapshot = registry.snapshot(scope, &features);

        assert!(snapshot.get("primary").is_some());
        assert!(snapshot.get("secret").is_none());
        assert_eq!(
            snapshot
                .feature_instance("primary")
                .map(FeatureInstanceId::as_str),
            Some("workspace-primary")
        );
        assert!(snapshot.feature_instance("secret").is_none());
    }

    #[test]
    fn stale_registration_cannot_remove_a_replacement() {
        let registry = ToolRegistry::new();
        let registration = registry
            .register_scoped(FeatureScopeId::GLOBAL, tool("read"))
            .unwrap();
        let replacement = registry.replace_scoped(FeatureScopeId::GLOBAL, tool("read"));
        drop(registration);
        assert!(registry
            .snapshot(
                FeatureScopeId::GLOBAL,
                &crate::features::standard_snapshot()
            )
            .get("read")
            .is_some());
        drop(replacement);
        assert!(registry
            .snapshot(
                FeatureScopeId::GLOBAL,
                &crate::features::standard_snapshot()
            )
            .get("read")
            .is_none());
    }
}
