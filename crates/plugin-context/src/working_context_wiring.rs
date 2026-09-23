//! Production wiring for the durable [`WorkingContextStore`] (feature B4).
//!
//! Single source of truth, consumed by both the legacy root composition
//! (`src/composition`) and `miumiu-bundle`.
//!
//! Two nucleus plugins:
//!
//! * [`WorkingContextStorePlugin`] — builds the filesystem-backed lease rooted
//!   at `paths.run_dir/working_context`, constructs a multi-run
//!   [`WorkingContextStore`], and publishes it under [`WORKING_CONTEXT`].
//! * [`WorkingContextAttachPlugin`] — depends on both the store and the
//!   [`ContextCoordinator`] ([`CONTEXT`]), then attaches the store so the
//!   coordinator can hand back the live per-run snapshot to the shadow
//!   side-channel.
//!
//! The store is multi-run: it serves every `run_id` from this one lease, with
//! per-run isolation enforced on disk. The run id is supplied per call by the
//! agent loop (derived from `RunContext.run_id`), so no process-level run id is
//! hardcoded here.

use std::sync::Arc;

use async_trait::async_trait;
use nucleus_core::{Context, Error, Plugin};

use plugin_config::PATHS;

use crate::{
    ContextCoordinator, FilesystemWorkingContextLease, WorkingContextStore, CONTEXT,
    WORKING_CONTEXT,
};

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Builds the filesystem-backed [`WorkingContextStore`] and publishes it under
/// [`WORKING_CONTEXT`].
pub struct WorkingContextStorePlugin;

#[async_trait]
impl Plugin for WorkingContextStorePlugin {
    fn name(&self) -> &str {
        "miumiu.working-context"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        DEPENDENCIES.get_or_init(|| vec![PATHS.name().to_string()])
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let paths = ctx.service_key(PATHS)?;
        let root = std::path::PathBuf::from(&paths.run_dir).join("working_context");
        let lease = Arc::new(FilesystemWorkingContextLease::new(root));
        let store =
            WorkingContextStore::persistent(lease, || chrono::Utc::now().timestamp_millis())
                .map_err(|error| apply_error(self.name(), error))?;
        ctx.provide_key(WORKING_CONTEXT, Arc::new(store)).await
    }
}

/// Attaches the published [`WorkingContextStore`] to the
/// [`ContextCoordinator`]. Side-effect plugin: links two already-mounted
/// services.
pub struct WorkingContextAttachPlugin;

#[async_trait]
impl Plugin for WorkingContextAttachPlugin {
    fn name(&self) -> &str {
        "miumiu.working-context-attach"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                WORKING_CONTEXT.name().to_string(),
                CONTEXT.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let store = ctx.service_key(WORKING_CONTEXT)?;
        let coordinator = ctx.service_key(CONTEXT)?;
        coordinator.attach_working_context(store);
        // P1-3: undo the attach on unload. Nucleus unwinds every effect when a
        // fiber unloads (App::shutdown unloads root fibers in reverse mount
        // order). Register a disposer so the working-context side-channel is
        // cleared on shutdown / plugin unload instead of leaving a stale store
        // wired into the coordinator. `provide_key` for the store is itself
        // auto-reversed; this only covers the out-of-band attach.
        ctx.effect_fn(move || {
            let coordinator = coordinator.clone();
            async move {
                coordinator.detach_working_context();
            }
        });
        Ok(())
    }
}
