//! Built-in tools receive a cancellation check. The host retains execution
//! leases, provenance, idempotency receipts and the final dispatch decision.
pub use miumiu_core::tool::{MemoryExposureContract, ToolEffectContract};
use miumiu_core::FeatureId;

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
    /// Whether the memory distiller may learn knowledge from this tool's
    /// results. Off unless the tool says so; only reading the public web does.
    pub distillable: bool,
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
            .field("distillable", &self.distillable)
            .finish()
    }
}

/// An immutable invocation prepared by its real handler for human approval.
/// Effective identity is hashed by the host. Only the preview is displayed.
pub struct PreparedEffect<H> {
    pub effective_input: serde_json::Value,
    pub description: String,
    pub handler: H,
}
