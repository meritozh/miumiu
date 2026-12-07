use crate::tools::process;
use miumiu_core::profiles::{FeatureId, PROCESS_SHELL};

use miumiu_contracts::tool::{
    NativeHandler as ToolHandler, NativeTool as Tool, Stopped, ToolEffectContract,
};
use miumiu_contracts::workspace::Workspace;

use std::sync::Arc;
use std::time::Duration;

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 120;

struct ShellHandler {
    sandbox: Arc<dyn Workspace>,
}

#[async_trait::async_trait]
impl ToolHandler for ShellHandler {
    fn effect_input(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let (command, _) = shell_arguments(input)?;
        Ok(serde_json::json!({"command":command,"workspace":self.sandbox.root()}))
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let (command, timeout_secs) = shell_arguments(input)?;

        process::run(
            command,
            self.sandbox.root(),
            Duration::from_secs(timeout_secs),
            context,
        )
        .await
    }
}

pub fn shell_arguments(input: &serde_json::Value) -> anyhow::Result<(&str, u64)> {
    let command = input["command"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing command"))?
        .trim();
    anyhow::ensure!(!command.is_empty(), "command is empty");
    let timeout = input["timeoutSecs"]
        .as_u64()
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);
    Ok((command, timeout))
}

fn native_shell_tool(sandbox: Arc<dyn Workspace>) -> Tool {
    Tool {
        name: "shell".into(),
        description: "Run a shell command in the workspace".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "timeoutSecs": { "type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECS },
            },
            "required": ["command"],
        }),
        output_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "exit_code": { "type": ["integer", "null"] },
                "success": { "type": "boolean" },
                "stdout": { "type": "string" },
                "stderr": { "type": "string" },
                "stdout_truncated": { "type": "boolean" },
                "stderr_truncated": { "type": "boolean" },
                "duration_ms": { "type": "integer" }
            },
            "required": [
                "command", "exit_code", "success", "stdout", "stderr",
                "stdout_truncated", "stderr_truncated", "duration_ms"
            ]
        }),
        feature: FeatureId::new(PROCESS_SHELL).expect("static feature id is valid"),
        effect: ToolEffectContract::non_idempotent_write()
            .with_cooperative_timeout(MAX_TIMEOUT_SECS * 1000),
        memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
        handler: Arc::new(ShellHandler { sandbox }),
    }
}


pub fn register_shell_tools(
    registry: &crate::tools::registry::ToolRegistry,
    scope: crate::features::FeatureScopeId,
    sandbox: Arc<crate::tools::sandbox::Sandbox>,
) -> anyhow::Result<crate::tools::registry::ToolRegistration> {
    registry.register_scoped(scope, shell_tool(sandbox))
}

pub fn shell_tool(sandbox: Arc<crate::tools::sandbox::Sandbox>) -> crate::tools::types::Tool {
    crate::tools::native::bind(native_shell_tool(sandbox))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureScopeId;
    use crate::tools::registry::{ToolRegistration, ToolRegistry};
    use crate::tools::sandbox::Sandbox;
    use crate::tools::types::ToolInvocationContext;
    
    fn shell_registry(
        root: &std::path::Path,
        scope: FeatureScopeId,
    ) -> (ToolRegistry, ToolRegistration) {
        let sandbox =
            Sandbox::new(root.to_path_buf(), crate::tools::sandbox::SandboxLimits::default()).unwrap();
        let registry = ToolRegistry::new();
        let registration = register_shell_tools(&registry, scope, sandbox).unwrap();
        (registry, registration)
    }

    #[test]
    fn shell_effect_identity_normalizes_execution_defaults_and_command_whitespace() {
        let temp = tempfile::tempdir().unwrap();
        let scope = FeatureScopeId::new(7);
        let (registry, _registration) = shell_registry(temp.path(), scope);
        let tool = registry
            .snapshot(scope, &crate::features::standard_snapshot())
            .get("shell")
            .unwrap();
        let plain = serde_json::json!({"command":"printf x >> audit.log"});
        let defaulted = serde_json::json!({"command":" printf x >> audit.log  ","timeoutSecs":30});
        assert_eq!(
            shell_arguments(&plain).unwrap(),
            shell_arguments(&defaulted).unwrap()
        );
        assert_eq!(
            tool.handler.effect_input(&plain).unwrap(),
            tool.handler.effect_input(&defaulted).unwrap()
        );
        assert_eq!(
            tool.handler.effect_input(&defaulted).unwrap(),
            tool.handler.effect_input(&plain).unwrap()
        );
        assert_ne!(
            tool.handler.effect_input(&plain).unwrap(),
            tool.handler
                .effect_input(&serde_json::json!({"command":"printf y >> different.log"}))
                .unwrap()
        );
    }

    #[tokio::test]
    async fn shell_tool_runs_in_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = FeatureScopeId::new(7);
        let (registry, _registration) = shell_registry(tmp.path(), scope);
        let features = crate::features::standard_snapshot();
        let result = registry
            .snapshot(scope, &features)
            .execute(
                "shell",
                &serde_json::json!({ "command": "pwd; printf ok" }),
                &ToolInvocationContext::new(scope, &features),
            )
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.output["success"].as_bool(), Some(true));
        assert!(result.output["stdout"]
            .as_str()
            .unwrap()
            .contains(tmp.path().to_str().unwrap()));
        assert!(result.output["stdout"].as_str().unwrap().contains("ok"));
    }

    #[tokio::test]
    async fn shell_tool_is_absent_outside_its_feature_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let shell_scope = FeatureScopeId::new(7);
        let other_scope = FeatureScopeId::new(8);
        let (registry, _registration) = shell_registry(tmp.path(), shell_scope);
        let features = crate::features::standard_snapshot();
        let result = registry
            .snapshot(other_scope, &features)
            .execute(
                "shell",
                &serde_json::json!({ "command": "printf nope" }),
                &ToolInvocationContext::new(other_scope, &features),
            )
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap().contains("not available"));
    }
}
