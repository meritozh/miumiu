use crate::features::{FeatureId, FeatureScopeId, PROCESS_SHELL};
use crate::tools::registry::{ToolRegistration, ToolRegistry};
use crate::tools::sandbox::Sandbox;
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 120;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

struct ShellHandler {
    sandbox: Arc<Sandbox>,
}

#[async_trait::async_trait]
impl ToolHandler for ShellHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let command = input["command"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing command"))?
            .trim();
        if command.is_empty() {
            anyhow::bail!("command is empty");
        }
        let timeout_secs = input["timeoutSecs"]
            .as_u64()
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);

        let started = Instant::now();
        let output = tokio::time::timeout(Duration::from_secs(timeout_secs), {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.arg("-lc")
                .arg(command)
                .current_dir(self.sandbox.root())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            cmd.output()
        })
        .await
        .map_err(|_| anyhow::anyhow!("command timed out after {timeout_secs}s"))??;

        let (stdout, stdout_truncated) = capped_output(&output.stdout);
        let (stderr, stderr_truncated) = capped_output(&output.stderr);
        Ok(serde_json::json!({
            "command": command,
            "exit_code": output.status.code(),
            "success": output.status.success(),
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "duration_ms": started.elapsed().as_millis(),
        }))
    }
}

fn capped_output(bytes: &[u8]) -> (String, bool) {
    let truncated = bytes.len() > MAX_OUTPUT_BYTES;
    let keep = if truncated {
        &bytes[..MAX_OUTPUT_BYTES]
    } else {
        bytes
    };
    let mut text = String::from_utf8_lossy(keep).to_string();
    if truncated {
        text.push_str("\n... [truncated]");
    }
    (text, truncated)
}

pub fn register_shell_tools(
    registry: &ToolRegistry,
    scope: FeatureScopeId,
    sandbox: Arc<Sandbox>,
) -> anyhow::Result<ToolRegistration> {
    registry.register_scoped(scope, shell_tool(sandbox))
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
        effect: ToolEffectContract::non_idempotent_write(),
        memory_exposure: crate::tools::types::MemoryExposureContract::none(),
        handler: Arc::new(ShellHandler { sandbox }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::types::ToolInvocationContext;

    fn shell_registry(
        root: &std::path::Path,
        scope: FeatureScopeId,
    ) -> (ToolRegistry, ToolRegistration) {
        let sandbox = Sandbox::new(
            root.to_path_buf(),
            crate::tools::sandbox::SandboxLimits::default(),
        )
        .unwrap();
        let registry = ToolRegistry::new();
        let registration = register_shell_tools(&registry, scope, sandbox).unwrap();
        (registry, registration)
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

        assert!(result.success);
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
