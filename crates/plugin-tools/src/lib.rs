//! Built-in tools receive a cancellation check. The host retains execution
//! leases, provenance, idempotency receipts and the final dispatch decision.
pub use miumiu_core::tool::{MemoryExposureContract, ToolEffectContract};
use miumiu_core::FeatureId;
use nucleus_core::{Context, Error, ServiceKey};
use std::sync::Arc;

/// A single tool: schema, owning feature, effect metadata, and handler.
///
/// Agent scopes determine which feature contributions are visible, so
/// execution has no separate permission lookup.
#[derive(Clone)]
pub struct Tool<H> {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// JSON Schema for the successful handler value. Graph plans pin the
    /// combined input/output contract hash and validate this schema after
    /// dispatch.
    pub output_schema: serde_json::Value,
    pub feature: FeatureId,
    pub effect: ToolEffectContract,
    pub memory_exposure: MemoryExposureContract,
    pub handler: H,
}

impl<H> std::fmt::Debug for Tool<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("output_schema", &self.output_schema)
            .field("feature", &self.feature)
            .field("effect", &self.effect)
            .field("memory_exposure", &self.memory_exposure)
            .finish()
    }
}

impl<H> Tool<H> {
    pub fn map_handler<T>(self, map: impl FnOnce(H) -> T) -> Tool<T> {
        Tool {
            name: self.name,
            description: self.description,
            input_schema: self.input_schema,
            output_schema: self.output_schema,
            feature: self.feature,
            effect: self.effect,
            memory_exposure: self.memory_exposure,
            handler: map(self.handler),
        }
    }
}
pub type NativeTool = Tool<Arc<dyn NativeHandler>>;
pub type Stopped<'a> = dyn Fn() -> bool + Sync + Send + 'a;
/// An immutable invocation prepared by its real handler for human approval.
/// Effective identity is hashed by the host. Only the preview is displayed.
pub struct PreparedEffect<H> {
    pub effective_input: serde_json::Value,
    pub description: String,
    pub handler: H,
}

#[async_trait::async_trait]
pub trait NativeHandler: Send + Sync {
    fn prepare_approval(
        &self,
        _input: &serde_json::Value,
    ) -> anyhow::Result<Option<PreparedEffect<Arc<dyn NativeHandler>>>> {
        Ok(None)
    }
    fn effect_input(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        Ok(input.clone())
    }
    async fn execute(
        &self,
        input: &serde_json::Value,
        stopped: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value>;
}

/// Dropping the returned registration releases exactly the tools in this mount.
pub trait NativeRegistry: Send + Sync {
    fn install(
        &self,
        scope: nucleus_core::ScopeId,
        tools: Vec<NativeTool>,
    ) -> anyhow::Result<Box<dyn Send + Sync>>;
}
pub const NATIVE_TOOLS: ServiceKey<dyn NativeRegistry> = ServiceKey::new("miumiu/native-tools");
pub fn install(ctx: &Context, plugin: &str, tools: Vec<NativeTool>) -> nucleus_core::Result<()> {
    let lease = ctx
        .service_key(NATIVE_TOOLS)?
        .install(ctx.scope(), tools)
        .map_err(|e| Error::ApplyFailed(plugin.to_string(), e.to_string()))?;
    ctx.effect_fn(move || async move { drop(lease) });
    Ok(())
}
