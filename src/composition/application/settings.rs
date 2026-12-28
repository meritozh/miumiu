//! File-backed settings have no store commit cursor. Serialize publication
//! with the write and reload, and give live inboxes a local invalidation.
use super::Composition;
use crate::llm::{magpie::GatewayReport, router::LlmRouter};
use anyhow::Result;
use plugin_config::RuntimePaths;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

impl Composition {
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    pub fn settings_revision(&self) -> watch::Receiver<u64> {
        self.settings.subscribe()
    }

    /// A rejected operation does not invalidate the last good configuration.
    /// A successful disk update that requires restart still invalidates it.
    pub fn update_settings<T, E>(&self, write: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let _writer = self
            .settings_writer
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let value = write()?;
        self.settings.send_modify(|n| *n = n.wrapping_add(1));
        Ok(value)
    }

    pub fn reload_llm(&self, preserve_live_route: bool) -> Result<()> {
        let config = super::host::config(&self.paths)?;
        self.registry()
            .reload(&config.llm, &config.magpie, preserve_live_route);
        Ok(())
    }

    pub async fn refresh_models(&self) -> GatewayReport {
        refresh_models(&self.router, &self.settings).await
    }

    pub async fn probe_magpie(&self, config: &plugin_config::MagpieConfig) -> GatewayReport {
        self.router.probe(config).await
    }
}

async fn refresh_models(router: &LlmRouter, revisions: &watch::Sender<u64>) -> GatewayReport {
    let (report, changed) = router.refresh_models().await;
    if changed {
        revisions.send_modify(|n| *n = n.wrapping_add(1));
    }
    report
}

pub(super) async fn keep_models(
    router: Arc<LlmRouter>,
    revisions: Arc<watch::Sender<u64>>,
    stop: CancellationToken,
) {
    let mut ticks = tokio::time::interval(Duration::from_secs(30));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tokio::select! {
        biased;
        _ = stop.cancelled() => {},
        _ = async {
            loop {
                ticks.tick().await;
                refresh_models(&router,&revisions).await;
            }
        } => {}
    }
}
