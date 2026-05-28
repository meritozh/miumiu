//! Registry for child agents spawned by future tool surface (roadmap item A:
//! the `task` tool). Each spawn registers a `SubAgentInfo`, reports status and
//! text deltas as the child runs, and finishes with a terminal status.
//!
//! Today no producer populates this — the TUI binds to an empty registry and
//! renders an empty state. Wiring the `task` tool to call `register` is the
//! next step.
//!
//! Mirrors `TaskBroker`'s shape so TUI consumers can subscribe with the same
//! pattern used for `Agent::subscribe()` and `TaskBroker::subscribe()`.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::broadcast;
use uuid::Uuid;

const SNAPSHOT_CAP: usize = 32;
const CHANNEL_CAP: usize = 256;
const LAST_TEXT_MAX: usize = 240;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentStatus {
    Spawning,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubAgentInfo {
    pub id: String,
    pub parent_id: Option<String>,
    pub label: String,
    pub status: SubAgentStatus,
    pub started_at_ts: i64,
    pub finished_at_ts: Option<i64>,
    pub last_text: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SubAgentEvent {
    Registered(SubAgentInfo),
    Status {
        id: String,
        status: SubAgentStatus,
    },
    Text {
        id: String,
        delta: String,
    },
    Finished {
        id: String,
        status: SubAgentStatus,
        error: Option<String>,
    },
}

pub struct SubAgentRegistry {
    inner: Mutex<Vec<SubAgentInfo>>,
    tx: broadcast::Sender<SubAgentEvent>,
}

impl SubAgentRegistry {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAP);
        Self {
            inner: Mutex::new(Vec::new()),
            tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SubAgentEvent> {
        self.tx.subscribe()
    }

    pub fn snapshot(&self) -> Vec<SubAgentInfo> {
        self.inner
            .lock()
            .expect("subagent registry mutex poisoned")
            .clone()
    }

    /// Register a new child agent. Returns a handle the producer holds for the
    /// lifetime of the child; dropping without `finish_ok`/`finish_err` marks
    /// the child as failed.
    pub fn register(
        self: &Arc<Self>,
        parent_id: Option<String>,
        label: impl Into<String>,
    ) -> SubAgentHandle {
        let info = SubAgentInfo {
            id: Uuid::new_v4().to_string(),
            parent_id,
            label: label.into(),
            status: SubAgentStatus::Spawning,
            started_at_ts: chrono::Utc::now().timestamp_millis(),
            finished_at_ts: None,
            last_text: None,
            error: None,
        };

        {
            let mut guard = self.inner.lock().expect("subagent registry mutex poisoned");
            guard.insert(0, info.clone());
            evict_overflow(&mut guard);
        }

        let _ = self.tx.send(SubAgentEvent::Registered(info.clone()));

        SubAgentHandle {
            id: info.id,
            registry: Arc::clone(self),
            consumed: false,
        }
    }

    fn record_status(&self, id: &str, status: SubAgentStatus) {
        {
            let mut guard = self.inner.lock().expect("subagent registry mutex poisoned");
            if let Some(entry) = guard.iter_mut().find(|entry| entry.id == id) {
                entry.status = status;
            }
        }
        let _ = self.tx.send(SubAgentEvent::Status {
            id: id.to_string(),
            status,
        });
    }

    fn record_text(&self, id: &str, delta: &str) {
        {
            let mut guard = self.inner.lock().expect("subagent registry mutex poisoned");
            if let Some(entry) = guard.iter_mut().find(|entry| entry.id == id) {
                let merged = match &entry.last_text {
                    Some(existing) => format!("{existing}{delta}"),
                    None => delta.to_string(),
                };
                entry.last_text = Some(truncate_tail(&merged, LAST_TEXT_MAX));
            }
        }
        let _ = self.tx.send(SubAgentEvent::Text {
            id: id.to_string(),
            delta: delta.to_string(),
        });
    }

    fn record_finish(&self, id: &str, status: SubAgentStatus, error: Option<String>) {
        {
            let mut guard = self.inner.lock().expect("subagent registry mutex poisoned");
            if let Some(entry) = guard.iter_mut().find(|entry| entry.id == id) {
                entry.status = status;
                entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                entry.error = error.clone();
            }
            evict_overflow(&mut guard);
        }
        let _ = self.tx.send(SubAgentEvent::Finished {
            id: id.to_string(),
            status,
            error,
        });
    }
}

impl Default for SubAgentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn evict_overflow(entries: &mut Vec<SubAgentInfo>) {
    while entries.len() > SNAPSHOT_CAP {
        let position = entries.iter().rposition(|entry| {
            matches!(entry.status, SubAgentStatus::Done | SubAgentStatus::Failed)
        });
        match position {
            Some(idx) => {
                entries.remove(idx);
            }
            None => break,
        }
    }
}

fn truncate_tail(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let skip = s.chars().count() - max;
    s.chars().skip(skip).collect()
}

pub struct SubAgentHandle {
    id: String,
    registry: Arc<SubAgentRegistry>,
    consumed: bool,
}

impl SubAgentHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn mark_running(&self) {
        self.registry.record_status(&self.id, SubAgentStatus::Running);
    }

    pub fn push_text(&self, delta: &str) {
        self.registry.record_text(&self.id, delta);
    }

    pub fn finish_ok(mut self) {
        self.consumed = true;
        self.registry
            .record_finish(&self.id, SubAgentStatus::Done, None);
    }

    pub fn finish_err(mut self, error: impl Into<String>) {
        self.consumed = true;
        self.registry
            .record_finish(&self.id, SubAgentStatus::Failed, Some(error.into()));
    }
}

impl Drop for SubAgentHandle {
    fn drop(&mut self) {
        if !self.consumed {
            self.registry.record_finish(
                &self.id,
                SubAgentStatus::Failed,
                Some("subagent handle dropped without completion".to_string()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_registry() -> Arc<SubAgentRegistry> {
        Arc::new(SubAgentRegistry::new())
    }

    #[tokio::test]
    async fn register_emits_event_and_stores_info() {
        let registry = fresh_registry();
        let mut rx = registry.subscribe();
        let handle = registry.register(None, "task: research");

        let event = rx.recv().await.unwrap();
        match event {
            SubAgentEvent::Registered(info) => {
                assert_eq!(info.label, "task: research");
                assert_eq!(info.status, SubAgentStatus::Spawning);
                assert_eq!(info.id, handle.id());
            }
            other => panic!("expected Registered, got {other:?}"),
        }
        let snap = registry.snapshot();
        assert_eq!(snap.len(), 1);
    }

    #[tokio::test]
    async fn lifecycle_running_then_text_then_done() {
        let registry = fresh_registry();
        let handle = registry.register(Some("parent-1".into()), "task: lookup");
        handle.mark_running();
        handle.push_text("hello ");
        handle.push_text("world");
        handle.finish_ok();

        let snap = registry.snapshot();
        let info = snap.first().unwrap();
        assert_eq!(info.status, SubAgentStatus::Done);
        assert_eq!(info.last_text.as_deref(), Some("hello world"));
        assert_eq!(info.parent_id.as_deref(), Some("parent-1"));
    }

    #[tokio::test]
    async fn dropped_handle_marks_failed() {
        let registry = fresh_registry();
        {
            let _h = registry.register(None, "soon dropped");
        }
        let snap = registry.snapshot();
        assert_eq!(snap[0].status, SubAgentStatus::Failed);
        assert!(snap[0].error.as_deref().unwrap().contains("dropped"));
    }

    #[tokio::test]
    async fn snapshot_cap_evicts_finished_entries() {
        let registry = fresh_registry();
        for i in 0..(SNAPSHOT_CAP + 8) {
            let h = registry.register(None, format!("child-{i}"));
            h.finish_ok();
        }
        let snap = registry.snapshot();
        assert!(snap.len() <= SNAPSHOT_CAP);
    }

    #[test]
    fn truncate_tail_keeps_last_max_chars() {
        let s: String = (0..300).map(|_| 'a').collect();
        let trimmed = truncate_tail(&s, 10);
        assert_eq!(trimmed.chars().count(), 10);
    }
}
