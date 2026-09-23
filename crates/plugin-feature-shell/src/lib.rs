//! Shell feature plugin.
//!
//! Owns the `shell` tool that executes a `/bin/sh -lc` command with its
//! working directory pinned to the workspace [`Sandbox`] root, plus the
//! nucleus `Plugin` that installs it under the `PROCESS_SHELL` feature scope.
//!
//! Dependency boundary: depends on miumiu-contracts + miumiu-core +
//! plugin-sandbox + plugin-tools + nucleus-core + tokio. It does NOT depend
//! on the root crate; the shared registry / sandbox are looked up through the
//! `plugin_tools::TOOLS` and `plugin_sandbox::SANDBOX` service keys.

use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use miumiu_contracts::features::PROCESS_SHELL;
use miumiu_core::{FeatureId, FeatureScopeId};
use nucleus_core::{Context, Error, Plugin};
use plugin_sandbox::Sandbox;
use plugin_tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use plugin_tools::{ToolRegistration, ToolRegistry, TOOLS};

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 120;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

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
        _context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let (command, timeout_secs) = shell_arguments(input)?;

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

fn shell_arguments(input: &serde_json::Value) -> anyhow::Result<(&str, u64)> {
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

/// Register the shell tool directly against a registry/scope pair.
pub fn register_shell_tool(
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
        memory_exposure: plugin_tools::types::MemoryExposureContract::none(),
        handler: Arc::new(ShellHandler { sandbox }),
    }
}

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Nucleus plugin that installs the shell tool under [`PROCESS_SHELL`].
/// Reads the shared [`ToolRegistry`] and workspace [`Sandbox`] from the
/// nucleus context.
pub struct ShellFeaturePlugin;

#[async_trait::async_trait]
impl Plugin for ShellFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.shell"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                TOOLS.name().to_string(),
                plugin_sandbox::SANDBOX.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let registry = ctx.service_key(TOOLS)?;
        let sandbox = ctx.service_key(plugin_sandbox::SANDBOX)?;
        let registration = registry
            .register_scoped(FeatureScopeId::new(ctx.scope()), shell_tool(sandbox))
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.effect_fn(move || async move {
            drop(registration);
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_sandbox::SandboxLimits;

    fn shell_registry(
        root: &std::path::Path,
        scope: FeatureScopeId,
    ) -> (ToolRegistry, ToolRegistration) {
        let sandbox = Sandbox::new(root.to_path_buf(), SandboxLimits::default()).unwrap();
        let registry = ToolRegistry::new();
        let registration = register_shell_tool(&registry, scope, sandbox).unwrap();
        (registry, registration)
    }

    #[test]
    fn shell_effect_identity_normalizes_execution_defaults_and_command_whitespace() {
        let temp = tempfile::tempdir().unwrap();
        let scope = FeatureScopeId::new(7);
        let (registry, _registration) = shell_registry(temp.path(), scope);
        let tool = registry
            .snapshot(scope, &miumiu_contracts::features::standard_snapshot())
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
        let features = miumiu_contracts::features::standard_snapshot();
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
        let features = miumiu_contracts::features::standard_snapshot();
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
