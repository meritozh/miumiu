//! Nucleus `miumiu.graph` plugin wiring.
//!
//! Builds the [`GraphEngine`] backed by [`RuntimeGraphExecutor`] and installs it
//! under [`GRAPH_RUNTIME`]. Consumed service names match the root composition
//! layer.

use std::sync::{Arc, OnceLock};

use nucleus_core::{Context as NucleusContext, Error, Plugin, ServiceKey};

use miumiu_core::{FeatureScopeId, FeatureSnapshot};
use plugin_config::AppConfig;
use plugin_context::ContextCoordinator;
use plugin_feature_memory::MemoryRuntimeServices;
use plugin_llm::LlmRouter;
use plugin_store::RuntimeStore;
use plugin_tools::ToolRegistry;

use crate::engine::{GraphEngine, GraphRecoveryReport};
use crate::planner::LlmGraphPlanner;
use crate::runtime_executor::{tool_contract_schema_hash, RuntimeGraphExecutor};
use crate::store::GraphStore;
use crate::ToolContract;

/// Handle bundle installed under [`GRAPH_RUNTIME`].
pub struct GraphRuntimeServices {
    pub engine: Arc<GraphEngine>,
    #[cfg(feature = "feature-workflow")]
    pub recovery: GraphRecoveryReport,
}

/// Service key under which the [`GraphRuntimeServices`] bundle is registered.
pub const GRAPH_RUNTIME: ServiceKey<GraphRuntimeServices> = ServiceKey::new("miumiu/graph-runtime");

fn graph_apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

pub fn tool_contracts(
    registry: &ToolRegistry,
    features: &FeatureSnapshot,
) -> nucleus_core::Result<Vec<ToolContract>> {
    registry
        .snapshot(FeatureScopeId::GLOBAL, features)
        .list_tools()
        .into_iter()
        .map(|tool| {
            let schema_hash =
                tool_contract_schema_hash(&tool.input_schema, &tool.output_schema, tool.effect)
                    .map_err(|error| graph_apply_error("miumiu.graph", error))?;
            Ok(ToolContract {
                name: tool.name,
                feature: tool.feature,
                description: tool.description,
                input_schema: tool.input_schema,
                output_schema: tool.output_schema,
                schema_hash: Some(schema_hash),
                effect_class: tool.effect.effect_class,
                supports_idempotency: tool.effect.supports_idempotency_key,
            })
        })
        .collect()
}

/// Nucleus plugin that builds the durable graph engine.
pub struct GraphPlugin;

#[async_trait::async_trait]
impl Plugin for GraphPlugin {
    fn name(&self) -> &str {
        "miumiu.graph"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                "miumiu/config".to_string(),
                "miumiu/runtime-store".to_string(),
                "miumiu/llm-router".to_string(),
                "miumiu/tool-runtime".to_string(),
                "miumiu/memory".to_string(),
                "miumiu/context".to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: NucleusContext) -> nucleus_core::Result<()> {
        let config = ctx.service::<AppConfig>("miumiu/config")?;
        let features = Arc::new(
            config
                .agents
                .default_snapshot()
                .map_err(|error| graph_apply_error(self.name(), error))?,
        );
        let store = ctx.service::<RuntimeStore>("miumiu/runtime-store")?;
        let router = ctx.service::<LlmRouter>("miumiu/llm-router")?;
        let tools = ctx.service::<ToolRegistry>("miumiu/tool-runtime")?;
        let memory = ctx.service::<MemoryRuntimeServices>("miumiu/memory")?;
        let coordinator = ctx.service::<ContextCoordinator>("miumiu/context")?;
        let executor = Arc::new(
            RuntimeGraphExecutor::new(
                tools.clone(),
                router.clone(),
                memory.runtime.clone(),
                FeatureScopeId::GLOBAL,
                features.clone(),
            )
            .with_context(coordinator.clone()),
        );
        let engine = Arc::new(
            GraphEngine::new(GraphStore::new(store), executor)
                .with_feature_snapshot(features.clone())
                .with_context(coordinator.clone())
                .with_planner(Arc::new(
                    LlmGraphPlanner::new(router).with_context(coordinator),
                )),
        );
        engine
            .set_tool_snapshot(tools.generation(), tool_contracts(&tools, &features)?)
            .await;
        let recovery = engine
            .recover_incomplete()
            .await
            .map_err(|error| graph_apply_error(self.name(), error))?;
        #[cfg(not(feature = "feature-workflow"))]
        let _ = recovery;
        ctx.provide_key(
            GRAPH_RUNTIME,
            Arc::new(GraphRuntimeServices {
                engine,
                #[cfg(feature = "feature-workflow")]
                recovery,
            }),
        )
        .await
    }
}
