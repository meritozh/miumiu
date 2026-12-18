//! The daemon's control events (`/v1/events`): the changes every client
//! follows, whichever session it shows. Created by the composition root, so
//! background tasks that change the session list announce it the same way
//! HTTP handlers do.
use std::sync::Arc;

use tokio::sync::broadcast;

use crate::daemon::protocol::DaemonEventPayload;
use crate::runtime::store::RuntimeStore;

/// How many sessions a session list carries, most recently active first.
pub(crate) const SESSION_LIST_LIMIT: usize = 100;

#[derive(Clone)]
pub struct ControlEvents {
    sender: broadcast::Sender<DaemonEventPayload>,
    store: Arc<RuntimeStore>,
}

impl ControlEvents {
    pub(crate) fn new(store: Arc<RuntimeStore>) -> Self {
        Self { sender: broadcast::channel(64).0, store }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEventPayload> {
        self.sender.subscribe()
    }

    pub fn emit(&self, payload: DaemonEventPayload) {
        let _ = self.sender.send(payload);
    }

    /// Tells clients the session list changed, with the list as it is now.
    pub async fn sessions_changed(&self) {
        match self.store.list_chat_sessions(SESSION_LIST_LIMIT).await {
            Ok(sessions) => self.emit(DaemonEventPayload::SessionsChanged(sessions)),
            Err(error) => tracing::warn!(%error, "listing sessions for a session-list event"),
        }
    }
}
