//! Read tools for a frozen local Git tree, shared with isolated external reviewers.
use super::drivers::checkout::Checkout;
use crate::{
    features::{FeatureId, FeatureScopeId, FeatureSnapshot, WORKSPACE_READ},
    tools::{
        native::bind,
        registry::{ToolRegistry, ToolSetSnapshot},
    },
};
use anyhow::{ensure, Result};
use miumiu_contracts::tool::{
    MemoryExposureContract, NativeHandler, NativeTool, Stopped, ToolEffectContract,
};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};

struct Read {
    name: &'static str,
    checkout: Arc<Checkout>,
}
#[async_trait::async_trait]
impl NativeHandler for Read {
    async fn execute(&self, input: &Value, stopped: &Stopped<'_>) -> Result<Value> {
        ensure!(!stopped(), "read cancelled");
        self.checkout.tool(self.name, input).await
    }
}

pub(crate) async fn snapshot(
    path: &Path,
    revision: &str,
    scope: FeatureScopeId,
    features: &FeatureSnapshot,
) -> Result<ToolSetSnapshot> {
    let checkout = Arc::new(Checkout::open(path).await?);
    ensure!(
        checkout.commit == revision,
        "checkout moved after admission"
    );
    let registry = ToolRegistry::new();
    let mut registrations = Vec::new();
    for (name, description, properties, required) in [
        (
            "list_files",
            "List regular files in the pinned revision. Use after to continue.",
            json!({"prefix":{"type":"string"},"after":{"type":"string"}}),
            json!([]),
        ),
        (
            "read_file",
            "Read a UTF-8 blob from the pinned revision. Continue at next_offset.",
            json!({"path":{"type":"string"},"offset":{"type":"integer","minimum":0}}),
            json!(["path"]),
        ),
    ] {
        let tool = NativeTool {
            name: name.into(),
            description: description.into(),
            input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            output_schema: json!({"type":"object"}),
            feature: FeatureId::new(WORKSPACE_READ)?,
            effect: ToolEffectContract::read_only().with_concurrent_reads(),
            memory_exposure: MemoryExposureContract::none(),
            handler: Arc::new(Read {
                name,
                checkout: checkout.clone(),
            }),
        };
        registrations.push(registry.register_scoped(scope, bind(tool))?);
    }
    let snapshot = registry.snapshot(scope, features);
    ensure!(
        snapshot.list_tools().len() == 2,
        "pinned Git read access unavailable"
    );
    Ok(snapshot)
}
