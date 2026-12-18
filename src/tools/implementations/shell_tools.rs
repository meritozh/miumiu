use crate::tools::process;
use crate::tools::sandbox::Sandbox;
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use miumiu_core::profiles::{FeatureId, PROCESS_SHELL};

use std::sync::Arc;
use std::time::Duration;

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 120;

struct ShellHandler {
    sandbox: Arc<Sandbox>,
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
        context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let (command, timeout_secs) = shell_arguments(input)?;

        process::run(
            command,
            self.sandbox.root(),
            Duration::from_secs(timeout_secs),
            || context.stopped(),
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

pub fn shell_tool(sandbox: Arc<Sandbox>) -> Tool {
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
        distillable: false,
        handler: Arc::new(ShellHandler { sandbox }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureScopeId;
    use crate::tools::registry::{ToolRegistration, ToolRegistry};
    use crate::tools::sandbox::SandboxLimits;

    fn shell_registry(root: &std::path::Path, scope: FeatureScopeId) -> (ToolRegistry, ToolRegistration) {
        let sandbox = Sandbox::new(root.to_path_buf(), SandboxLimits::default()).unwrap();
        let registry = ToolRegistry::new();
        let registration = registry.register_scoped(scope, shell_tool(sandbox)).unwrap();
        (registry, registration)
    }

    #[tokio::test]
    async fn shell_effect_identity_and_scoped_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = FeatureScopeId::new(7);
        let other = FeatureScopeId::new(8);
        let (registry, _registration) = shell_registry(tmp.path(), scope);
        let features = crate::features::standard_snapshot();
        let snap = registry.snapshot(scope, &features);

        let tool = snap.get("shell").unwrap();
        let plain = serde_json::json!({"command":"printf x >> audit.log"});
        let defaulted = serde_json::json!({"command":" printf x >> audit.log  ","timeoutSecs":30});
        assert_eq!(tool.handler.effect_input(&plain).unwrap(), tool.handler.effect_input(&defaulted).unwrap());
        assert_ne!(tool.handler.effect_input(&plain).unwrap(), tool.handler.effect_input(&serde_json::json!({"command":"printf y >> other.log"})).unwrap());

        let result = snap.execute("shell", &serde_json::json!({ "command": "pwd; printf ok" }), &ToolInvocationContext::new(scope, &features)).await;
        assert!(result.success, "{:?}", result.error);
        assert!(result.output["stdout"].as_str().unwrap().contains("ok"));

        let denied = registry.snapshot(other, &features).execute("shell", &serde_json::json!({ "command": "printf nope" }), &ToolInvocationContext::new(other, &features)).await;
        assert!(!denied.success && denied.error.unwrap().contains("not available"));
    }
}
