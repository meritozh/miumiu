//! Bind workspace-scoped tool sets to kernel calls.
mod session;
pub use session::SessionToolHost;

use super::{
    registry::ToolSetSnapshot,
    types::{Tool, ToolInvocationContext, ToolOutcome},
};
use crate::kernel::ports::{Invocation, ToolHost, ToolOffer};
use miumiu_core::{
    decide::{args_digest, Completion},
    entry::Execution,
    permission::exposes,
    profiles::{EXTENSION_MCP, PROCESS_SHELL},
    session::{SessionKind, SessionSpec, ToolDefinition},
    tool::ApprovalClass,
};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

pub struct SnapshotHost {
    cwd: PathBuf,
    tools: ToolSetSnapshot,
    workspace_revision: String,
}

impl SnapshotHost {
    pub fn new(cwd: PathBuf, tools: ToolSetSnapshot) -> Self {
        Self {
            cwd,
            workspace_revision: "fixed".into(),
            tools,
        }
    }

    fn scoped(&self, session: &SessionSpec) -> anyhow::Result<ToolSetSnapshot> {
        anyhow::ensure!(
            self.cwd == session.cwd,
            "tool snapshot belongs to another workspace"
        );
        // A fork of a child keeps the narrower tool set in its new chat head.
        let mut tools =
            if matches!(session.kind, SessionKind::Child { .. }) || session.forked_from.is_some() {
                self.tools.attenuated(&session.features)?
            } else {
                anyhow::ensure!(
                    self.tools.feature_digest() == session.features.digest,
                    "tool snapshot belongs to another profile"
                );
                self.tools.clone()
            };
        tools.retain(|t| {
            session.features.contains_feature_id(t.feature.as_str())
                && exposes(&t.effect, &session.mode_ceiling)
        });
        Ok(tools)
    }

    fn offer(&self, tool: Tool) -> ToolOffer {
        let generation = self
            .tools
            .binding_generation(&tool.name)
            .expect("offers are drawn from this snapshot");
        let execution = match tool.feature.as_str() {
            PROCESS_SHELL => Execution::Shell,
            EXTENSION_MCP => Execution::Mcp,
            _ => Execution::Builtin,
        };
        ToolOffer {
            definition: ToolDefinition {
                name: tool.name,
                description: tool.description,
                parameters: tool.input_schema,
            },
            effect: tool.effect,
            execution,
            revision: format!("{generation}:{}", self.workspace_revision),
        }
    }

    fn prepare(&self, call: &Invocation<'_>) -> anyhow::Result<ToolSetSnapshot> {
        let mut tools = self.scoped(call.session)?;
        // Child calls can only be opened by the tree actor. Don't make a
        // back door through the validated snapshot available to wrappers.
        tools.retain(|t| t.effect.approval != ApprovalClass::Child);
        let policy = &call.intent.policy;
        let tool = tools
            .get(&policy.tool)
            .ok_or_else(|| anyhow::anyhow!("tool unavailable"))?;
        let offer = self.offer(tool);
        anyhow::ensure!(
            policy.permitted
                && policy.target == self.cwd.to_string_lossy()
                && policy.revision == offer.revision
                && policy.execution == offer.execution
                && call.intent.effect == offer.effect.effect_class
                && policy.args_digest == args_digest(call.arguments),
            "tool dispatch differs from the authorized attempt"
        );
        validate_tool_arguments(&policy.tool, &offer.definition.parameters, call.arguments)
            .map_err(anyhow::Error::msg)?;
        Ok(tools)
    }
}

fn validate_tool_arguments(
    tool_name: &str,
    schema: &serde_json::Value,
    args: &serde_json::Value,
) -> Result<(), String> {
    let has_structure = schema.get("properties").is_some()
        || schema.get("type").is_some()
        || schema.get("required").is_some();
    if !has_structure {
        return Ok(());
    }
    let compiled = jsonschema::Validator::new(schema)
        .map_err(|e| format!("tool '{tool_name}' has invalid input schema: {e}"))?;
    compiled
        .validate(args)
        .map_err(|e| format!("tool '{tool_name}' arguments failed schema validation: {e}"))
}

#[async_trait::async_trait]
impl ToolHost for SnapshotHost {
    fn snapshot(&self, session: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>> {
        Ok(self
            .scoped(session)?
            .list_tools()
            .into_iter()
            .map(|tool| self.offer(tool))
            .collect())
    }

    async fn invoke(&self, call: Invocation<'_>, stop: CancellationToken) -> Completion {
        let tools = match self.prepare(&call) {
            Ok(tools) => tools,
            Err(err) => return Completion::Err(err.to_string()),
        };
        // A cooperative handler observes the kernel token directly. Always
        // drain its actual result, since cancellation cannot rule out a write.
        let context = ToolInvocationContext::for_call(tools.scope(), &call.session.features, stop);
        let result = tools
            .execute(&call.intent.policy.tool, call.arguments, &context)
            .await;
        match result.outcome {
            ToolOutcome::Succeeded => Completion::Ok(result.output.to_string()),
            ToolOutcome::EffectUnknown => Completion::EffectUnknown,
            ToolOutcome::RejectedBeforeDispatch | ToolOutcome::FailedNoEffect => {
                Completion::Err(result.error.unwrap_or_else(|| "tool failed".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{
        implementations::file_tools::file_tools, registry::ToolRegistry, sandbox::Sandbox,
    };
    use miumiu_core::{
        entry::{Intent, ToolPolicy},
        permission::{EffectiveMode, InteractionMode},
        profiles::standard_snapshot,
        session::{AgentRef, CallId, Model, SessionId, SessionKind},
        FeatureScopeId,
    };
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn external_schema_refs_are_rejected_without_fetching() {
        // An MCP server controls its tools' schemas; compiling one must not reach the network.
        let started = std::time::Instant::now();
        let error = validate_tool_arguments(
            "mcp__remote__lookup",
            &serde_json::json!({"type": "object", "properties": {"q": {"$ref": "http://192.0.2.1:9/x.json"}}}),
            &serde_json::json!({"q": "x"}),
        )
        .unwrap_err();
        assert!(error.contains("invalid input schema"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn scoped_read_uses_the_frozen_handler_and_rejects_a_changed_call() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("note"), "checked in the sandbox").unwrap();
        let sandbox = Sandbox::new(tmp.path().to_owned(), Default::default()).unwrap();
        let id = SessionId(Uuid::now_v7());
        let session = SessionSpec {
            id,
            session_root: id,
            disclose_memory: false,
            memory_visible_from: 1,
            kind: SessionKind::Chat,
            agent: AgentRef::Builtin {
                route: "test".into(),
            },
            cwd: sandbox.root().to_owned(),
            agents_files: Vec::new(),
            project: None,
            mode_ceiling: EffectiveMode {
                interaction: InteractionMode::Plan,
                ..Default::default()
            },
            features: standard_snapshot(),
            model: Model {
                id: "mock-model".into(),
                reasoning_effort: None,
            },
            forked_from: None,
            epoch: 1,
            visible_from: 1,
        };
        let scope = FeatureScopeId::new(9);
        let registry = ToolRegistry::new();
        let handles: Vec<_> = file_tools(sandbox)
            .into_iter()
            .map(|tool| registry.register_scoped(scope, tool).unwrap())
            .collect();
        let host = SnapshotHost::new(
            session.cwd.clone(),
            registry.snapshot(scope, &session.features),
        );
        drop(handles);
        let offers = host.snapshot(&session).unwrap();
        assert!(!offers.iter().any(|offer| offer.definition.name == "write"));
        let read = offers
            .iter()
            .find(|offer| offer.definition.name == "read")
            .unwrap();
        let args = json!({"path": "note"});
        let intent = Intent {
            call: CallId(Uuid::now_v7()),
            attempt: 1,
            effect: read.effect.effect_class,
            key: None,
            claim: None,
            policy: ToolPolicy {
                execution: read.execution,
                tool: read.definition.name.clone(),
                args_digest: args_digest(&args),
                target: session.cwd.display().to_string(),
                revision: read.revision.clone(),
                boundary: [0; 32],
                permitted: true,
                receiver_guarantee: None,
            },
        };
        let invoke = |arguments| Invocation {
            session: &session,
            intent: &intent,
            arguments,
        };
        let Completion::Ok(text) = host.invoke(invoke(&args), CancellationToken::new()).await
        else {
            panic!("read failed")
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap()["content"],
            "checked in the sandbox"
        );
        let _replacement = registry
            .register_scoped(scope, host.tools.get("read").unwrap())
            .unwrap();
        let rebound = SnapshotHost::new(
            session.cwd.clone(),
            registry.snapshot(scope, &session.features),
        );
        assert!(
            matches!(rebound.invoke(invoke(&args), CancellationToken::new()).await,
            Completion::Err(e) if e.contains("authorized attempt"))
        );
        let changed = json!({"path":"other"});
        assert!(
            matches!(host.invoke(invoke(&changed), CancellationToken::new()).await,
            Completion::Err(e) if e.contains("authorized attempt"))
        );
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(matches!(host.invoke(invoke(&args), stop).await,
            Completion::Err(e) if e.contains("cancelled")));
        let mut child = session.clone();
        child.kind = SessionKind::Child {
            parent: id,
            call: intent.call,
        };
        child.id = SessionId(Uuid::now_v7());
        child.features = session
            .features
            .attenuate("child", &[miumiu_core::profiles::WORKSPACE_READ])
            .unwrap();
        assert!(host
            .snapshot(&child)
            .unwrap()
            .iter()
            .any(|t| t.definition.name == "read"));
        child.kind = SessionKind::Chat;
        child.forked_from = Some((id, 1));
        assert!(host.snapshot(&child).is_ok());
        child
            .features
            .grants
            .values_mut()
            .next()
            .unwrap()
            .config_digest
            .push('x');
        assert!(host.snapshot(&child).is_err());

        let mut changed = session.clone();
        changed.cwd.push("elsewhere");
        assert!(host.snapshot(&changed).is_err());
    }
}
