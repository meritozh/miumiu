pub mod process;
use miumiu_core::profiles::{FeatureId, PROCESS_SHELL};

use miumiu_contracts::tool::{
    NativeHandler as ToolHandler, NativeTool as Tool, Stopped, ToolEffectContract,
};
use miumiu_contracts::workspace::{Workspace, WORKSPACE};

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

pub fn shell_tool(sandbox: Arc<dyn Workspace>) -> Tool {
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

pub struct ShellFeaturePlugin;
#[async_trait::async_trait]
impl nucleus_core::Plugin for ShellFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.shell"
    }
    fn inject(&self) -> &[String] {
        static DEPS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        DEPS.get_or_init(|| {
            vec![
                miumiu_contracts::tool::NATIVE_TOOLS.name().into(),
                WORKSPACE.name().into(),
            ]
        })
    }
    async fn apply(&self, ctx: nucleus_core::Context) -> nucleus_core::Result<()> {
        let tools = vec![shell_tool(ctx.service_key(WORKSPACE)?)];
        miumiu_contracts::tool::install(&ctx, self.name(), tools)
    }
}
