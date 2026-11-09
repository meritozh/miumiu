use crate::features::FeatureScopeId;
use crate::tools::sandbox::Sandbox;
use crate::tools::{
    native::bind,
    registry::{ToolRegistration, ToolRegistry},
    types::Tool,
};
use std::sync::Arc;
pub fn register_shell_tools(
    registry: &ToolRegistry,
    scope: FeatureScopeId,
    sandbox: Arc<Sandbox>,
) -> anyhow::Result<ToolRegistration> {
    registry.register_scoped(scope, shell_tool(sandbox))
}

pub fn shell_tool(sandbox: Arc<Sandbox>) -> Tool {
    bind(plugin_shell::shell_tool(sandbox))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::types::ToolInvocationContext;
    use plugin_shell::shell_arguments;

    fn shell_registry(
        root: &std::path::Path,
        scope: FeatureScopeId,
    ) -> (ToolRegistry, ToolRegistration) {
        let sandbox =
            Sandbox::new(root.to_path_buf(), plugin_sandbox::SandboxLimits::default()).unwrap();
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
