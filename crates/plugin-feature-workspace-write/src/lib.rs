//! Workspace write feature plugin.
//!
//! Owns the mutating filesystem tools — `write`, `edit` — jailed to the
//! workspace [`Sandbox`], plus the nucleus `Plugin` that installs them under
//! the `WORKSPACE_WRITE` feature scope.
//!
//! Dependency boundary: depends on miumiu-contracts + miumiu-core +
//! plugin-sandbox + plugin-tools + nucleus-core. It does NOT depend on the
//! root crate; the shared registry / sandbox are looked up through the
//! `plugin_tools::TOOLS` and `plugin_sandbox::SANDBOX` service keys.

use std::sync::{Arc, OnceLock};

use miumiu_contracts::features::WORKSPACE_WRITE;
use miumiu_core::{FeatureId, FeatureScopeId};
use nucleus_core::{Context, Error, Plugin};
use plugin_sandbox::Sandbox;
use plugin_tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use plugin_tools::{ToolRegistration, ToolRegistry, TOOLS};

struct WriteHandler {
    sandbox: Arc<Sandbox>,
}
#[async_trait::async_trait]
impl ToolHandler for WriteHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let content = input["content"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing content"))?;

        let max = self.sandbox.limits().max_write_bytes as usize;
        if content.len() > max {
            anyhow::bail!(
                "content size {} exceeds max_write_bytes {}",
                content.len(),
                max
            );
        }

        let resolved = self.sandbox.jail(path)?;
        // Guard against writing to special files (devices, pipes, etc.) if they
        // somehow exist inside the workspace boundary.
        if resolved.exists() {
            let meta = std::fs::symlink_metadata(&resolved)?;
            if !meta.is_file() {
                anyhow::bail!(
                    "refusing to write to non-regular file: {}",
                    resolved.display()
                );
            }
        }
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write(&resolved, content.as_bytes())?;
        Ok(serde_json::json!({ "ok": true }))
    }
}

struct EditHandler {
    sandbox: Arc<Sandbox>,
}
#[async_trait::async_trait]
impl ToolHandler for EditHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing path"))?;
        let old_text = input["oldText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing oldText"))?;
        let new_text = input["newText"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing newText"))?;
        let resolved = self.sandbox.jail(path)?;
        // Guard against reading from special files inside the workspace.
        if resolved.exists() {
            let meta = std::fs::symlink_metadata(&resolved)?;
            if !meta.is_file() {
                anyhow::bail!("refusing to edit non-regular file: {}", resolved.display());
            }
        }
        let content = std::fs::read_to_string(&resolved)?;
        if !content.contains(old_text) {
            anyhow::bail!("oldText not found in {}", resolved.display());
        }
        let new_content = content.replace(old_text, new_text);
        let max = self.sandbox.limits().max_write_bytes as usize;
        if new_content.len() > max {
            anyhow::bail!(
                "edited content size {} exceeds max_write_bytes {}",
                new_content.len(),
                max
            );
        }
        atomic_write(&resolved, new_content.as_bytes())?;
        Ok(serde_json::json!({ "ok": true }))
    }
}

fn atomic_write(target: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let file_name = target.file_name().and_then(|s| s.to_str()).unwrap_or("tmp");
    let tmp = dir.join(format!(".{file_name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, target)?;
    Ok(())
}

/// Register the mutating file tools (write, edit) as complete `Tool` structs.
pub fn write_tools(sandbox: Arc<Sandbox>) -> Vec<Tool> {
    vec![
        Tool {
            name: "write".into(),
            description: "Create or overwrite files".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                },
                "required": ["path", "content"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": { "ok": { "const": true } },
                "required": ["ok"]
            }),
            feature: FeatureId::new(WORKSPACE_WRITE).expect("static feature id is valid"),
            effect: ToolEffectContract::non_idempotent_write(),
            memory_exposure: plugin_tools::types::MemoryExposureContract::none(),
            handler: Arc::new(WriteHandler {
                sandbox: sandbox.clone(),
            }),
        },
        Tool {
            name: "edit".into(),
            description: "Search-and-replace edits".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "oldText": { "type": "string" },
                    "newText": { "type": "string" },
                },
                "required": ["path", "oldText", "newText"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": { "ok": { "const": true } },
                "required": ["ok"]
            }),
            feature: FeatureId::new(WORKSPACE_WRITE).expect("static feature id is valid"),
            effect: ToolEffectContract::non_idempotent_write(),
            memory_exposure: plugin_tools::types::MemoryExposureContract::none(),
            handler: Arc::new(EditHandler { sandbox }),
        },
    ]
}

/// Register the mutating file tools directly against a registry/scope pair.
pub fn register_write_tools(
    registry: &ToolRegistry,
    scope: FeatureScopeId,
    sandbox: Arc<Sandbox>,
) -> anyhow::Result<Vec<ToolRegistration>> {
    write_tools(sandbox)
        .into_iter()
        .map(|tool| registry.register_scoped(scope, tool))
        .collect()
}

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Nucleus plugin that installs the mutating file tools under
/// [`WORKSPACE_WRITE`]. Reads the shared [`ToolRegistry`] and workspace
/// [`Sandbox`] from the nucleus context.
pub struct WorkspaceWriteFeaturePlugin;

#[async_trait::async_trait]
impl Plugin for WorkspaceWriteFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.workspace-write"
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
        let mut registrations = Vec::new();
        for tool in write_tools(sandbox) {
            registrations.push(
                registry
                    .register_scoped(FeatureScopeId::new(ctx.scope()), tool)
                    .map_err(|error| apply_error(self.name(), error))?,
            );
        }
        ctx.effect_fn(move || async move {
            drop(registrations);
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_sandbox::SandboxLimits;

    fn fresh_sandbox(tmp: &tempfile::TempDir) -> Arc<Sandbox> {
        Sandbox::new(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap()
    }

    fn context() -> ToolInvocationContext {
        ToolInvocationContext::global(&miumiu_contracts::features::standard_snapshot())
    }

    #[tokio::test]
    async fn write_rejects_oversized_content() {
        let tmp = tempfile::tempdir().unwrap();
        let limits = SandboxLimits {
            max_write_bytes: 16,
            ..SandboxLimits::default()
        };
        let sandbox = Sandbox::new(tmp.path().to_path_buf(), limits).unwrap();
        let h = WriteHandler { sandbox };
        let big = "x".repeat(32);
        let err = h
            .execute(
                &serde_json::json!({"path": "out.txt", "content": big}),
                &context(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("max_write_bytes"));
    }

    #[tokio::test]
    async fn write_is_atomic() {
        let tmp = tempfile::tempdir().unwrap();
        let h = WriteHandler {
            sandbox: fresh_sandbox(&tmp),
        };
        h.execute(
            &serde_json::json!({"path": "out.txt", "content": "hello"}),
            &context(),
        )
        .await
        .unwrap();
        let p = tmp.path().join("out.txt");
        assert_eq!(std::fs::read_to_string(p).unwrap(), "hello");
        let entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(!entries.iter().any(|n| n.ends_with(".tmp")));
    }
}
