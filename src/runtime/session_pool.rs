//! Resource ownership for named chat sessions. An active or borrowed session
//! cannot be displaced by another session's admission.
use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};
use tokio::sync::Mutex;

use crate::runtime::chat_runtime::SessionAgent;

pub struct SessionPool {
    limit: usize,
    entries: Mutex<HashMap<String, Arc<SessionAgent>>>,
}

#[derive(Debug)]
pub struct SessionCapacity(pub usize);

impl std::fmt::Display for SessionCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "session capacity {} is fully occupied by active turns",
            self.0
        )
    }
}

impl std::error::Error for SessionCapacity {}

impl SessionPool {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            entries: Default::default(),
        }
    }

    pub async fn open<F: Future<Output = anyhow::Result<Arc<SessionAgent>>>>(
        &self,
        id: &str,
        restore: impl FnOnce() -> F,
    ) -> anyhow::Result<Arc<SessionAgent>> {
        let mut entries = self.entries.lock().await;
        if let Some(existing) = entries.get(id) {
            return Ok(existing.clone());
        }
        let replace = if entries.len() >= self.limit {
            Some(
                entries
                    .iter()
                    .filter(|(_, s)| !s.is_busy() && Arc::strong_count(s) == 1)
                    .min_by_key(|(_, s)| s.last_active_seconds())
                    .map(|(id, _)| id.clone())
                    .ok_or(SessionCapacity(self.limit))?,
            )
        } else {
            None
        };
        let session = restore().await?;
        if let Some(old) = replace {
            entries.remove(&old);
        }
        entries.insert(id.to_owned(), session.clone());
        Ok(session)
    }

    pub async fn get(&self, id: &str) -> Option<Arc<SessionAgent>> {
        self.entries.lock().await.get(id).cloned()
    }

    pub async fn len(&self) -> usize {
        self.entries.lock().await.len()
    }

    pub async fn remove(&self, id: &str) -> bool {
        if let Some(removed) = self.entries.lock().await.remove(id) {
            removed.cancel_active_turn();
            true
        } else {
            false
        }
    }

    pub async fn cleanup_idle(&self, now: u64, timeout: Duration) -> usize {
        let mut entries = self.entries.lock().await;
        let before = entries.len();
        entries.retain(|_, s| {
            let evict = !s.is_busy()
                && Arc::strong_count(s) == 1
                && now.saturating_sub(s.last_active_seconds()) > timeout.as_secs();
            if evict {
                s.cancel_active_turn();
            }
            !evict
        });
        before - entries.len()
    }

    pub async fn cancel_all(&self) {
        for session in self.entries.lock().await.values() {
            session.cancel_active_turn();
        }
    }
}
