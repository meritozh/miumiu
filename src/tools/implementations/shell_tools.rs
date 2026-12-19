use crate::tools::process;
use crate::tools::sandbox::Sandbox;
use crate::tools::types::{NoToolEffect, Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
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
        // The workspace needs no opening: a workspace inside a protected
        // directory exposes nothing of it, as to the file tools.
        let confinement = self.sandbox.shell_confinement(None).map_err(NoToolEffect::new)?;
        process::run(
            command,
            confinement,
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
        description: "Run a shell command in the workspace. It runs confined: MiuMiu's data and credential stores (except reading ~/.ssh) are off limits, and only a few environment variables are passed on.".into(),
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
        confined_registry(Sandbox::new(root.to_path_buf(), SandboxLimits::default()).unwrap(), scope)
    }

    fn confined_registry(sandbox: Arc<Sandbox>, scope: FeatureScopeId) -> (ToolRegistry, ToolRegistration) {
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

    async fn run(registry: &ToolRegistry, scope: FeatureScopeId, command: &str) -> crate::tools::types::ToolResult {
        let features = crate::features::standard_snapshot();
        let snapshot = registry.snapshot(scope, &features);
        snapshot.execute("shell", &serde_json::json!({ "command": command }), &ToolInvocationContext::new(scope, &features)).await
    }

    /// The shell runs in its workspace, under the sandbox's protected paths, with
    /// only the allowlisted environment and the names config `shellEnv` adds.
    #[tokio::test]
    async fn the_shell_reaches_neither_protected_paths_nor_the_daemons_secrets() {
        use crate::tools::confinement::{shell_environment, ProcessPolicy, SANDBOX_EXEC};
        use crate::tools::sandbox::{ProtectedPath, Protection};
        use std::ffi::OsString;
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".aws")).unwrap();
        std::fs::write(workspace.join(".aws/credentials"), "aws-secret").unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("config.json"), "api-key").unwrap();
        // HOME is the tempdir, so the login shell reads no owner profile.
        let daemon = [
            ("HOME", tmp.path().to_str().unwrap()),
            ("PATH", "/usr/bin:/bin"),
            ("SSH_AUTH_SOCK", "/private/tmp/agent.sock"),
            ("AWS_SECRET_ACCESS_KEY", "aws-env-secret"),
            ("MIUMIU_PASSED", "passed-on"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let processes = ProcessPolicy::probe(SANDBOX_EXEC.into(), shell_environment(daemon, &["MIUMIU_PASSED".into()])).await;
        let protected = [
            ProtectedPath::new(&data, Protection::DaemonOwned),
            ProtectedPath::new(workspace.join(".aws"), Protection::Credential),
        ];
        let sandbox = Sandbox::protecting(workspace.clone(), SandboxLimits::default(), &protected, &[], processes).unwrap();
        let scope = FeatureScopeId::new(9);
        let (registry, _registration) = confined_registry(sandbox, scope);

        let config = data.join("config.json");
        for denied in ["cat .aws/credentials".to_string(), format!("cat {}", config.display()), format!("ln -s {} c && cat c", config.display())] {
            let result = run(&registry, scope, &denied).await;
            assert!(result.success, "{:?}", result.error);
            assert_eq!(result.output["success"], false, "{denied}");
            assert!(result.output["stderr"].as_str().unwrap().contains("Operation not permitted"), "{denied}: {}", result.output);
        }
        let result = run(&registry, scope, "echo made > made.txt && env").await;
        assert_eq!(result.output["command"], "echo made > made.txt && env");
        let env = result.output["stdout"].as_str().unwrap();
        assert!(env.contains("SSH_AUTH_SOCK=/private/tmp/agent.sock") && env.contains("MIUMIU_PASSED=passed-on"), "{env}");
        assert!(!env.contains("AWS_SECRET_ACCESS_KEY"), "{env}");
        assert_eq!(std::fs::read_to_string(workspace.join("made.txt")).unwrap(), "made\n");
    }

    /// Without a working sandbox-exec the shell runs nothing, and says so before
    /// any effect.
    #[tokio::test]
    async fn the_shell_refuses_to_run_unconfined() {
        let tmp = tempfile::tempdir().unwrap();
        let processes = crate::tools::confinement::ProcessPolicy::probe("/nonexistent/sandbox-exec".into(), Vec::new()).await;
        let sandbox = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &[], &[], processes).unwrap();
        let scope = FeatureScopeId::new(10);
        let (registry, _registration) = confined_registry(sandbox, scope);
        let result = run(&registry, scope, "touch ran").await;
        assert_eq!(result.error.as_deref(), Some("process confinement unavailable"));
        assert_eq!(result.outcome, miumiu_core::tool::ToolOutcome::FailedNoEffect);
        assert!(!tmp.path().join("ran").exists());
    }
}
