//! Scoped tool registry with generation-safe reversible registrations.

use crate::features::{FeatureInstanceId, FeatureScopeId, FeatureSnapshot};
use crate::tools::types::{Tool, ToolInvocationContext, ToolOutcome, ToolResult};
use futures::FutureExt;
use std::collections::{BTreeMap, HashMap};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, RwLock, Weak};

/// Longest tool name the model providers accept.
const MAX_TOOL_NAME_BYTES: usize = 64;

/// Tool names are sent verbatim to the model providers, which accept only
/// `^[A-Za-z0-9_-]{1,64}$` (Anthropic Messages tool names, OpenAI function names).
pub(crate) fn validate_tool_name(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !name.is_empty()
            && name.len() <= MAX_TOOL_NAME_BYTES
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "tool name `{name}` must be 1-{MAX_TOOL_NAME_BYTES} ASCII letters, digits, `_` or `-`"
    );
    Ok(())
}

/// The provider-safe name of an extension tool whose own names (MCP server and tool
/// names, skill package and script names) may hold any characters:
/// `{namespace}__{part}__{part}`. When a character had to be replaced or the name is too
/// long, a hash of the original parts is appended so distinct tools keep distinct names.
pub(crate) fn extension_tool_name(namespace: &str, parts: &[&str]) -> String {
    let raw = std::iter::once(namespace).chain(parts.iter().copied()).collect::<Vec<_>>().join("__");
    let safe: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    if safe == raw && safe.len() <= MAX_TOOL_NAME_BYTES {
        return safe;
    }
    let suffix = &blake3::hash(raw.as_bytes()).to_hex()[..8];
    let keep = MAX_TOOL_NAME_BYTES - suffix.len() - 1;
    format!("{}_{suffix}", &safe[..safe.len().min(keep)])
}

#[derive(Debug, Clone)]
struct RegisteredTool {
    generation: u64,
    tool: Tool,
}

#[derive(Default)]
struct RegistryState {
    next_generation: u64,
    next_scope: u64,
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
    pub(crate) fn replace_if_present(&mut self, tool: Tool) {
        let tools = Arc::make_mut(&mut self.tools);
        if let Some(entry) = tools.get_mut(&tool.name) {
            if entry.tool.feature == tool.feature {
                entry.tool = tool;
            }
        }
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
    ) -> ToolResult {
        self.execute_prepared(tool_name, input, context, None).await
    }

    pub(crate) async fn execute_prepared(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
        prepared: Option<&Arc<dyn crate::tools::types::ToolHandler>>,
    ) -> ToolResult {
        if context.feature_scope != self.scope
            || context.feature_digest.as_deref() != Some(self.feature_digest.as_str())
        {
            return ToolResult::rejected("tool snapshot belongs to a different feature scope");
        }
        let Some(tool) = self.tools.get(tool_name) else {
            return ToolResult::rejected(format!(
                "tool is not available in this feature scope: {tool_name}"
            ));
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
                return ToolResult::rejected(error.to_string());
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
            return ToolResult::rejected(error.to_string());
        }
        if context.stopped()
            || crate::runtime::blocking::Attempt::current().is_some_and(|a| a.stop.is_cancelled())
        {
            return ToolResult::rejected("attempt cancelled before dispatch");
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
                    && FeatureInstanceId::new(entry.tool.feature.as_str()).is_ok_and(|instance| {
                        execution
                            .features()
                            .contains_instance(&instance, &entry.tool.feature)
                    })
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
        self.insert_tool(scope, tool, false)
    }

    pub fn replace_scoped(&self, scope: FeatureScopeId, tool: Tool) -> ToolRegistration {
        self.insert_tool(scope, tool, true)
            .expect("replacing tool never fails duplicate check")
    }

    fn insert_tool(
        &self,
        scope: FeatureScopeId,
        tool: Tool,
        replace: bool,
    ) -> anyhow::Result<ToolRegistration> {
        validate_tool_name(&tool.name)?;
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|error| error.into_inner());
        state.next_scope = state.next_scope.max(scope.get());
        let key = (scope, tool.name.clone());
        if !replace {
            anyhow::ensure!(
                !state.tools.contains_key(&key),
                "tool `{}` is already registered in scope {}",
                tool.name,
                scope.get()
            );
        }
        state.next_generation = state.next_generation.saturating_add(1);
        let generation = state.next_generation;
        let name = tool.name.clone();
        state.tools.insert(key, RegisteredTool { generation, tool });
        Ok(ToolRegistration {
            state: Arc::downgrade(&self.state),
            scope,
            name,
            generation,
        })
    }

    pub(crate) fn replace_scoped_set(
        &self,
        scope: FeatureScopeId,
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
            validate_tool_name(name)?;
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
            state
                .tools
                .insert((scope, name.clone()), RegisteredTool { generation, tool });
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

    /// Whether a tool registered as `name`, in any scope, lets the memory
    /// distiller learn from its results. An unknown name is not distillable.
    #[cfg(feature = "feature-memory")]
    pub(crate) fn distillable(&self, name: &str) -> bool {
        let state = self.state.read().unwrap_or_else(|error| error.into_inner());
        state
            .tools
            .iter()
            .any(|((_, registered), entry)| registered == name && entry.tool.distillable)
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
        for target_scope in [
            Some(FeatureScopeId::GLOBAL),
            (scope != FeatureScopeId::GLOBAL).then_some(scope),
        ]
        .into_iter()
        .flatten()
        {
            for ((entry_scope, name), entry) in &state.tools {
                if *entry_scope == target_scope
                    && (!entry.tool.handler.requires_user_turn() || user_turn.is_some())
                    && FeatureInstanceId::new(entry.tool.feature.as_str()).is_ok_and(|instance| {
                        features.contains_instance(&instance, &entry.tool.feature)
                    })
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
) -> ToolResult {
    let tool_name = tool.name.as_str();
    let handler_future = AssertUnwindSafe(tool.handler.execute_with_sources(input, context));
    match handler_future.catch_unwind().await {
        Ok(Ok(output)) => ToolResult {
            context_sources: output.sources,
            success: true,
            output: output.value,
            outcome: ToolOutcome::Succeeded,
            error: None,
        },
        Ok(Err(error)) => ToolResult {
            context_sources: Vec::new(),
            success: false,
            output: serde_json::Value::Null,
            outcome: if error.is::<crate::tools::types::NoToolEffect>() {
                ToolOutcome::FailedNoEffect
            } else {
                ToolOutcome::dispatched_failure(tool.effect)
            },
            error: Some(error.to_string()),
        },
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
            ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::dispatched_failure(tool.effect),
                error: Some(format!("tool handler panicked: {message}")),
            }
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
            distillable: false,
            handler: Arc::new(Echo),
        }
    }

    #[test]
    fn tool_names_are_provider_safe_and_extension_names_stay_distinct() {
        let registry = ToolRegistry::new();
        for bad in ["", "server:tool", "plugin.deploy", "has space", &"x".repeat(65)] {
            assert!(registry.register_scoped(FeatureScopeId::GLOBAL, tool(bad)).is_err(), "{bad:?}");
        }
        assert_eq!(extension_tool_name("mcp", &["github", "search_issues"]), "mcp__github__search_issues");
        let dotted = extension_tool_name("mcp", &["my.server", "a.b"]);
        let underscored = extension_tool_name("mcp", &["my_server", "a_b"]);
        let long = extension_tool_name("skill", &["plugin.instance", &"script".repeat(20)]);
        assert_ne!(dotted, underscored);
        for name in [&dotted, &underscored, &long] {
            validate_tool_name(name).unwrap();
            assert!(registry.register_scoped(FeatureScopeId::GLOBAL, tool(name)).is_ok());
        }
        assert_eq!(long, extension_tool_name("skill", &["plugin.instance", &"script".repeat(20)]));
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
            mmdb::Database::create(temp.path().join("context"))
                .unwrap(),
        );
        let runtime = Arc::new(
            crate::runtime::store::RuntimeStore::open(temp.path().join("runtime")).unwrap(),
        );
        let context = crate::runtime::context::ContextCoordinator::new(database, runtime).unwrap();
        let features = crate::features::standard_snapshot();
        let run = crate::runtime::run::RunContext::chat("snapshot-source", &features);
        let source = context
            .append_once(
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
            .await;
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
            .await;
        assert_eq!(wrong_scope.outcome, ToolOutcome::RejectedBeforeDispatch);

        let wrong_features = FeatureSnapshot::default();
        let wrong_digest = snapshot
            .execute(
                "read",
                &json!({}),
                &ToolInvocationContext::new(scope, &wrong_features),
            )
            .await;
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
                let nested = snapshot.execute("write", input, context).await;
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
            .await;
        assert_eq!(allowed.outcome, ToolOutcome::Succeeded);
        assert_eq!(
            allowed.output,
            json!({"outcome": ToolOutcome::Succeeded, "success": true})
        );

        let result = child_snapshot
            .execute("forward", &json!({}), &invocation)
            .await;
        assert_eq!(result.outcome, ToolOutcome::Succeeded);
        assert_eq!(
            result.output,
            json!({"outcome": ToolOutcome::RejectedBeforeDispatch, "success": false})
        );
    }

    #[test]
    fn snapshot_visibility_is_bound_to_canonical_feature_instance() {
        let registry = ToolRegistry::new();
        let scope = FeatureScopeId::new(7);
        let _read = registry.register_scoped(scope, tool("read")).unwrap();
        let custom_instance = FeatureProfile {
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
        assert!(registry.snapshot(scope, &custom_instance).get("read").is_none());
        assert!(registry.snapshot(scope, &crate::features::standard_snapshot()).get("read").is_some());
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
