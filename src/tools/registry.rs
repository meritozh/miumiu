//! Scoped tool registry with generation-safe reversible registrations.
//!
//! The implementation was moved to the `plugin-tools` crate (Phase 2b). This
//! module is now a re-export shim so existing `crate::tools::registry::*`
//! paths keep working unchanged.

pub use plugin_tools::registry::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::standard_snapshot;
    use crate::runtime::context::ContextCoordinator;
    use crate::runtime::run::RunContext;
    use crate::runtime::store::RuntimeStore;
    use crate::tools::types::{
        DerivedToolOutput, MemoryExposureContract, ToolEffectContract, ToolHandler,
        ToolInvocationContext, ToolOutcome,
    };
    use serde_json::json;
    use std::sync::Arc;

    struct SourcedEcho(mmdb::context::RecordPin);

    #[async_trait::async_trait]
    impl ToolHandler for SourcedEcho {
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _context: &ToolInvocationContext,
        ) -> anyhow::Result<serde_json::Value> {
            anyhow::bail!("dispatch must retain the derived-output contract")
        }

        async fn execute_with_sources(
            &self,
            input: &serde_json::Value,
            _context: &ToolInvocationContext,
        ) -> anyhow::Result<DerivedToolOutput> {
            Ok(DerivedToolOutput {
                value: input.clone(),
                sources: vec![self.0.clone()],
            })
        }
    }

    #[tokio::test]
    async fn snapshot_preserves_derived_sources_after_registration_is_disposed() {
        let temp = tempfile::tempdir().unwrap();
        let database = Arc::new(
            mmdb::native_memory::MemoryDatabase::create_context(temp.path().join("context"))
                .unwrap(),
        );
        let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let context = ContextCoordinator::new(database, runtime).unwrap();
        let features = standard_snapshot();
        let run = RunContext::chat("snapshot-source", &features);
        let source = context
            .append(
                &run,
                "source".into(),
                mmdb::context::HistoryKind::Notice,
                json!({"text": "original evidence"}),
            )
            .await
            .unwrap();
        let registry = ToolRegistry::new();
        let scope = crate::features::FeatureScopeId::new(7);
        let definition = crate::tools::types::Tool {
            name: "sourced".to_string(),
            description: "sourced".to_string(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).unwrap(),
            effect: ToolEffectContract::read_only(),
            memory_exposure: MemoryExposureContract::none(),
            handler: Arc::new(SourcedEcho(source.pin.clone())),
        };
        let registration = registry.register_scoped(scope, definition).unwrap();
        let snapshot = registry.snapshot(scope, &features);
        registration.dispose();
        assert!(registry.snapshot(scope, &features).get("sourced").is_none());

        let result = snapshot
            .execute(
                "sourced",
                &json!({"copied": "original evidence"}),
                &ToolInvocationContext::new(scope, &features).with_run(run),
            )
            .await
            .unwrap();
        assert_eq!(result.outcome, ToolOutcome::Succeeded);
        assert_eq!(result.output, json!({"copied": "original evidence"}));
        assert_eq!(result.context_sources, vec![source.pin]);
    }
}
