//! Registry for child agents spawned by tool surface (e.g. agents-as-tools
//! pattern). Each spawn registers a `SubAgentInfo`, reports status and text
//! deltas as the child runs, and finishes with a terminal status.
//!
//! Mirrors `TaskBroker`'s shape so TUI consumers can subscribe with the same
//! pattern used for `Agent::subscribe()` and `TaskBroker::subscribe()`.
//!
//! Abort propagation: when the main agent is aborted (via `abort_all_turns`
//! or `shutdown`), `abort_all()` sets the cooperative-cancellation flag on
//! every running sub-agent so their agent loops terminate promptly.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SNAPSHOT_CAP: usize = 32;
const CHANNEL_CAP: usize = 256;
const LAST_TEXT_MAX: usize = 240;

pub use miumiu_contracts::progress::{SubAgentEvent, SubAgentInfo, SubAgentStatus};
pub struct SubAgentRegistry {
    inner: Mutex<Vec<SubAgentInfo>>,
    tx: broadcast::Sender<SubAgentEvent>,
    /// Cancellation tokens for durable child graph runs.
    graph_cancellation: Mutex<HashMap<String, CancellationToken>>,
}

impl SubAgentRegistry {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAP);
        Self {
            inner: Mutex::new(Vec::new()),
            tx,
            graph_cancellation: Mutex::new(HashMap::new()),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SubAgentEvent> {
        self.tx.subscribe()
    }

    pub fn snapshot(&self) -> Vec<SubAgentInfo> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Register a new child agent. Returns a handle the producer holds for the
    /// lifetime of the child.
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
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

    /// Register cancellation for a durable child graph. If the visible child
    /// was already marked aborted during a registration race, cancel the
    /// token immediately.
    pub fn register_graph_cancellation(&self, id: &str, token: CancellationToken) {
        let already_aborted = self
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|entry| entry.id == id)
            .is_some_and(|entry| entry.status == SubAgentStatus::Aborted);
        if already_aborted {
            token.cancel();
            return;
        }
        self.graph_cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_string(), token);
    }

    /// Abort all currently running sub-agents by setting their cooperative-
    /// cancellation flags. Each sub-agent's agent loop checks the flag at
    /// every model-call / tool-call / text-delta boundary (via `AbortHook`),
    /// so an abort lands promptly rather than waiting for the full turn to
    /// finish.
    ///
    /// Also marks any `Running` / `Spawning` entries as `Aborted` in the
    /// snapshot and emits `Finished { status: Aborted }` events so the UI
    /// updates immediately.
    pub fn abort_all(&self) {
        let graph_cancellation = {
            let mut guard = self
                .graph_cancellation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *guard)
        };
        for token in graph_cancellation.values() {
            token.cancel();
        }

        let mut aborted_ids: Vec<String> = Vec::new();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for entry in guard.iter_mut() {
                if matches!(
                    entry.status,
                    SubAgentStatus::Spawning | SubAgentStatus::Running
                ) {
                    entry.status = SubAgentStatus::Aborted;
                    entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                    if entry.error.is_none() {
                        entry.error = Some("aborted by parent".to_string());
                    }
                    aborted_ids.push(entry.id.clone());
                }
            }
        }

        for id in &aborted_ids {
            let _ = self.tx.send(SubAgentEvent::Finished {
                id: id.clone(),
                status: SubAgentStatus::Aborted,
                error: Some("aborted by parent".to_string()),
            });
        }

        if !graph_cancellation.is_empty() || !aborted_ids.is_empty() {
            tracing::info!(
                "aborted {} sub-agent(s) ({} graph handles, {} in-flight entries)",
                aborted_ids.len().max(graph_cancellation.len()),
                graph_cancellation.len(),
                aborted_ids.len()
            );
        }

        drop(graph_cancellation);
    }

    pub fn record_status(&self, id: &str, status: SubAgentStatus) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.iter_mut().find(|entry| entry.id == id) {
                entry.status = status;
            }
        }
        let _ = self.tx.send(SubAgentEvent::Status {
            id: id.to_string(),
            status,
        });
    }

    pub fn record_text(&self, id: &str, delta: &str) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

    pub fn record_finish(&self, id: &str, status: SubAgentStatus, error: Option<String>) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.iter_mut().find(|entry| entry.id == id) {
                // Don't overwrite an Aborted status with a later Done/Failed
                // that races in from the spawned task after abort_all().
                if !matches!(entry.status, SubAgentStatus::Aborted) {
                    entry.status = status;
                }
                entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                if entry.error.is_none() {
                    entry.error = error.clone();
                }
            }
            evict_overflow(&mut guard);
        }
        {
            let mut tokens = self
                .graph_cancellation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            tokens.remove(id);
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
            matches!(
                entry.status,
                SubAgentStatus::Done | SubAgentStatus::Failed | SubAgentStatus::Aborted
            )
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
        self.registry
            .record_status(&self.id, SubAgentStatus::Running);
    }

    pub fn finish(mut self, status: SubAgentStatus, error: Option<String>) {
        self.consumed = true;
        self.registry.record_finish(&self.id, status, error);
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

    #[test]
    fn lifecycle_and_drop_failure() {
        let registry = Arc::new(SubAgentRegistry::new());
        let mut rx = registry.subscribe();
        let h = registry.register(Some("parent-1".into()), "task: lookup");
        assert!(matches!(rx.try_recv().unwrap(), SubAgentEvent::Registered(ref i) if i.status == SubAgentStatus::Spawning));
        h.mark_running();
        registry.record_text(h.id(), "hello world");
        h.finish(SubAgentStatus::Done, None);
        let snap = registry.snapshot();
        assert_eq!((snap[0].status, snap[0].last_text.as_deref(), snap[0].parent_id.as_deref()), (SubAgentStatus::Done, Some("hello world"), Some("parent-1")));

        drop(registry.register(None, "soon dropped"));
        let snap = registry.snapshot();
        assert_eq!(snap[0].status, SubAgentStatus::Failed);
        assert!(snap[0].error.as_deref().unwrap().contains("dropped"));
    }

    #[test]
    fn abort_cancels_tokens_and_late_finish_cannot_overwrite_aborted() {
        let registry = Arc::new(SubAgentRegistry::new());
        let h = registry.register(None, "graph-child");
        h.mark_running();
        let token = CancellationToken::new();
        registry.register_graph_cancellation(h.id(), token.clone());
        registry.abort_all();
        assert!(token.is_cancelled());
        assert_eq!(registry.snapshot()[0].status, SubAgentStatus::Aborted);

        h.finish(SubAgentStatus::Done, None);
        assert_eq!(registry.snapshot()[0].status, SubAgentStatus::Aborted);

        let racing = registry.register(None, "racing");
        tracing_noop(&racing);
        registry.abort_all();
        let late_token = CancellationToken::new();
        registry.register_graph_cancellation(racing.id(), late_token.clone());
        assert!(late_token.is_cancelled());
    }

    fn tracing_noop(h: &SubAgentHandle) {
        h.mark_running();
    }

    #[test]
    fn snapshot_cap_and_truncate_tail() {
        let registry = Arc::new(SubAgentRegistry::new());
        for i in 0..(SNAPSHOT_CAP + 8) {
            registry.register(None, format!("child-{i}")).finish(SubAgentStatus::Done, None);
        }
        assert!(registry.snapshot().len() <= SNAPSHOT_CAP);
        assert_eq!(truncate_tail(&"a".repeat(300), 10).len(), 10);
    }
}
