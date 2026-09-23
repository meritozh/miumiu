//! Memory feature plugin crate.
//!
//! Owns the durable long-term-memory subsystem: [`system::AssistantMemory`]
//! projection queue, the LLM-driven [`inference::LlmMemoryInference`] extraction
//! / dream / lawyer stages, the durable [`pipeline`], and the background
//! [`worker`] loop that drains the projection queue.
//!
//! Dependency boundary: depends on `miumiu-contracts` +
//! `miumiu-storage-contracts` + `plugin-store` + `plugin-runs` + `plugin-tools`
//! + `plugin-llm` + `nucleus-core` + `mmdb` + `tokio`. It does NOT open the
//! context database itself: callers hand it an already-open
//! `mmdb::native_memory::MemoryDatabase` (obtained from the context coordinator).
//! The nucleus `Plugin` wiring and service-key glue stay in the root crate until
//! the consuming service keys are relocated in a later phase.

pub mod inference;
pub mod pipeline;
pub mod reset;
pub mod system;
pub mod worker;

use std::sync::Arc;

use nucleus_core::ServiceKey;

pub use worker::memory_worker_loop;

use system::{AssistantMemory, OperatorMemoryHandle, RuntimeMemoryHandle};

/// Bundle of handles installed under the `miumiu/memory` service.
///
/// Relocated here from the root composition layer (Phase 7a) so consuming
/// feature crates (`plugin-sessions`, `plugin-graph`) can name the handle
/// without depending on the root package.
pub struct MemoryRuntimeServices {
    pub memory: Arc<AssistantMemory>,
    pub runtime: RuntimeMemoryHandle,
    pub operator: OperatorMemoryHandle,
    pub wakeup_tx: tokio::sync::mpsc::Sender<()>,
}

/// Service key under which the [`MemoryRuntimeServices`] bundle is registered.
pub const MEMORY: ServiceKey<MemoryRuntimeServices> = ServiceKey::new("miumiu/memory");

// ---------------------------------------------------------------------------
// Nucleus plugin (migrated from root `src/composition/plugins.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin};

use inference::LlmMemoryInference;

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Nucleus plugin that registers the context tool, boots the durable memory
/// projection queue, spawns the background worker, and publishes
/// [`MemoryRuntimeServices`] under [`MEMORY`].
pub struct MemoryPlugin;

#[async_trait::async_trait]
impl Plugin for MemoryPlugin {
    fn name(&self) -> &str {
        "miumiu.memory"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_config::CONFIG.name().to_string(),
                plugin_config::PATHS.name().to_string(),
                plugin_store::STORE.name().to_string(),
                plugin_context::CONTEXT.name().to_string(),
                plugin_runs::RUNS.name().to_string(),
                plugin_tools::TOOLS.name().to_string(),
                plugin_llm::LLM_ROUTER.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(plugin_config::CONFIG)?;
        let store = ctx.service_key(plugin_store::STORE)?;
        let router = ctx.service_key(plugin_llm::LLM_ROUTER)?;
        let coordinator = ctx.service_key(plugin_context::CONTEXT)?;
        let registration = ctx
            .service_key(plugin_tools::TOOLS)?
            .register_scoped(
                miumiu_core::FeatureScopeId::new(ctx.scope()),
                coordinator.tool(),
            )
            .map_err(|error| apply_error(self.name(), error))?;
        ctx.effect_fn(move || async move {
            drop(registration);
        });
        let inference = Arc::new(
            LlmMemoryInference::from_config(router, &config.llm)
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let bootstrap = AssistantMemory::bootstrap_with_inference(
            coordinator.database.clone(),
            store,
            inference,
        );
        let report = bootstrap
            .memory
            .drain(std::time::Duration::ZERO)
            .await
            .map_err(|error| apply_error(self.name(), error))?;
        if report.pending_jobs > 0 {
            tracing::info!(
                accepted_jobs = report.accepted_jobs,
                pending_jobs = report.pending_jobs,
                "reconciled memory turn boundaries; projection work remains durable"
            );
        }
        let (wakeup_tx, wakeup_rx) = tokio::sync::mpsc::channel(1);
        let worker = tokio::spawn(memory_worker_loop(bootstrap.memory.clone(), wakeup_rx));
        let _ = wakeup_tx.try_send(());
        let memory = bootstrap.memory.clone();
        ctx.try_effect_fn(move || async move {
            worker.abort();
            match worker.await {
                Ok(()) => {}
                Err(error) if error.is_cancelled() => {}
                Err(error) => return Err(format!("memory worker failed: {error}")),
            }
            memory
                .drain(std::time::Duration::from_secs(10))
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        ctx.provide_key(
            MEMORY,
            Arc::new(MemoryRuntimeServices {
                memory: bootstrap.memory,
                runtime: bootstrap.runtime,
                operator: bootstrap.operator,
                wakeup_tx,
            }),
        )
        .await
    }
}
