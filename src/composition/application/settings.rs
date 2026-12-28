//! File-backed settings have no store commit cursor. Serialize publication
//! with the write and reload, and give live inboxes a local invalidation.
use super::Composition;
use crate::llm::{
    catalog::load_catalog,
    types::{ProviderId, TaskType},
};
use anyhow::Result;
use plugin_config::RuntimePaths;
use tokio::sync::watch;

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

    pub fn has_provider(&self, provider: ProviderId) -> bool {
        self.router.has_provider(provider)
    }

    pub fn reload_providers(&self, preserve_live_route: bool) -> Result<()> {
        let mut config = super::host::config(&self.paths)?.llm.clone();
        let catalog = load_catalog(&self.paths)?;
        if let Some(route) = self
            .registry()
            .route_for(TaskType::Chat)
            .filter(|_| preserve_live_route)
        {
            config.routing.insert(TaskType::Chat, route);
        }
        self.registry().reload(catalog, &config)
    }
}
