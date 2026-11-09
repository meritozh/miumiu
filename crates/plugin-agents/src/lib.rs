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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SNAPSHOT_CAP: usize = 32;
const CHANNEL_CAP: usize = 256;
const LAST_TEXT_MAX: usize = 240;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentStatus {
    Spawning,
    Running,
    Done,
    Failed,
    /// Sub-agent was aborted because its parent turn was cancelled or the
    /// runtime is shutting down. Distinct from `Failed` so the UI can show
    /// "aborted" rather than a generic error.
    Aborted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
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
    /// Cooperative-cancellation flags for running sub-agents, keyed by
    /// sub-agent ID. `abort_all()` sets each to `true` so the agent loop
    /// terminates at the next model-call / tool-call / text-delta boundary.
    abort_handles: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Cancellation tokens for durable child graph runs. These complement
    /// agent-loop flags because graph-backed delegates are no longer driven
    /// by a directly owned `Agent`.
    graph_cancellation: Mutex<HashMap<String, CancellationToken>>,
}

impl SubAgentRegistry {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAP);
        Self {
            inner: Mutex::new(Vec::new()),
            tx,
            abort_handles: Mutex::new(HashMap::new()),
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

    /// Register a sub-agent's cooperative-cancellation flag so `abort_all()`
    /// can trip it. Called by the delegate tool right after constructing the
    /// child `Agent`.
    pub fn register_abort_handle(&self, id: &str, handle: Arc<AtomicBool>) {
        let mut guard = self.abort_handles.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(id.to_string(), handle);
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
        // 1. Set every registered abort flag so the agent loops notice.
        let handles = {
            let mut guard = self.abort_handles.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };

        for flag in handles.values() {
            flag.store(true, Ordering::SeqCst);
        }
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

        // 2. Mark in-flight entries as Aborted in the snapshot and emit
        //    Finished events so the TUI reflects the cancellation right away.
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

        if !handles.is_empty() || !graph_cancellation.is_empty() || !aborted_ids.is_empty() {
            tracing::info!(
                "aborted {} sub-agent(s) ({} agent handles, {} graph handles, {} in-flight entries)",
                aborted_ids
                    .len()
                    .max(handles.len())
                    .max(graph_cancellation.len()),
                handles.len(),
                graph_cancellation.len(),
                aborted_ids.len()
            );
        }

        // Keep the handles alive until here so the stores are visible before
        // the Arcs are dropped.
        drop(handles);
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
        // Remove the abort handle — the sub-agent is no longer running so
        // there is nothing to abort.
        {
            let mut handles = self.abort_handles.lock().unwrap_or_else(|e| e.into_inner());
            handles.remove(id);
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

    /// Mark the handle as consumed *without* recording a finish status. Used
    /// when the spawned sub-agent already called `record_finish` itself (e.g.
    /// the delegate tool records Done/Failed from inside the spawned task) so
    /// the handle's Drop impl doesn't overwrite it with a spurious "dropped"
    /// failure.
    pub fn consume(mut self) {
        self.consumed = true;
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
    async fn consume_prevents_drop_failure() {
        let registry = fresh_registry();
        {
            let h = registry.register(None, "consumed");
            h.mark_running();
            // Simulate the inner task recording its own finish.
            registry.record_finish(h.id(), SubAgentStatus::Done, None);
            h.consume(); // Should NOT overwrite with "dropped" failure.
        }
        let snap = registry.snapshot();
        assert_eq!(snap[0].status, SubAgentStatus::Done);
    }

    #[tokio::test]
    async fn abort_all_sets_flags_and_marks_running_as_aborted() {
        let registry = fresh_registry();
        let h1 = registry.register(None, "agent-1");
        h1.mark_running();
        let h2 = registry.register(None, "agent-2");
        h2.mark_running();

        let flag1 = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::new(AtomicBool::new(false));
        registry.register_abort_handle(h1.id(), flag1.clone());
        registry.register_abort_handle(h2.id(), flag2.clone());

        let mut rx = registry.subscribe();
        // Drain initial events.
        while rx.try_recv().is_ok() {}

        registry.abort_all();

        // Abort flags should be set.
        assert!(flag1.load(Ordering::SeqCst));
        assert!(flag2.load(Ordering::SeqCst));

        // Snapshot should show Aborted.
        let snap = registry.snapshot();
        assert!(snap.iter().all(|e| e.status == SubAgentStatus::Aborted));

        // Finished events should have been emitted.
        let mut aborted_events = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(
                ev,
                SubAgentEvent::Finished {
                    status: SubAgentStatus::Aborted,
                    ..
                }
            ) {
                aborted_events += 1;
            }
        }
        assert_eq!(aborted_events, 2);
    }

    #[tokio::test]
    async fn abort_all_cancels_durable_graph_tokens() {
        let registry = fresh_registry();
        let handle = registry.register(None, "graph-child");
        handle.mark_running();
        let token = CancellationToken::new();
        registry.register_graph_cancellation(handle.id(), token.clone());

        registry.abort_all();

        assert!(token.is_cancelled());
        assert_eq!(registry.snapshot()[0].status, SubAgentStatus::Aborted);
    }

    #[tokio::test]
    async fn graph_registration_after_abort_is_cancelled_immediately() {
        let registry = fresh_registry();
        let handle = registry.register(None, "racing-graph-child");
        handle.mark_running();
        registry.abort_all();

        let token = CancellationToken::new();
        registry.register_graph_cancellation(handle.id(), token.clone());

        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn record_finish_does_not_overwrite_aborted() {
        let registry = fresh_registry();
        let h = registry.register(None, "will-be-aborted");
        h.mark_running();

        registry.abort_all();
        assert_eq!(registry.snapshot()[0].status, SubAgentStatus::Aborted);

        // A late "Done" from the spawned task should not overwrite Aborted.
        registry.record_finish(h.id(), SubAgentStatus::Done, None);
        assert_eq!(registry.snapshot()[0].status, SubAgentStatus::Aborted);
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

    #[tokio::test]
    async fn snapshot_cap_evicts_aborted_entries() {
        let registry = fresh_registry();
        for i in 0..(SNAPSHOT_CAP + 8) {
            let h = registry.register(None, format!("child-{i}"));
            h.mark_running();
        }
        registry.abort_all();
        let snap = registry.snapshot();
        // After abort_all, all entries are Aborted (terminal), so eviction
        // should kick in on the next register. Verify Aborted counts as
        // terminal for the evict_overflow helper.
        let mut entries = snap.clone();
        evict_overflow(&mut entries);
        assert!(entries.len() <= SNAPSHOT_CAP);
    }

    #[test]
    fn truncate_tail_keeps_last_max_chars() {
        let s: String = (0..300).map(|_| 'a').collect();
        let trimmed = truncate_tail(&s, 10);
        assert_eq!(trimmed.chars().count(), 10);
    }
}

use nucleus_core::{Plugin, ServiceKey};
pub const SUBAGENTS: ServiceKey<SubAgentRegistry> = ServiceKey::new("miumiu/subagents");

pub struct SubagentRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for SubagentRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.subagents"
    }

    async fn apply(&self, ctx: nucleus_core::Context) -> nucleus_core::Result<()> {
        ctx.provide_key(SUBAGENTS, Arc::new(SubAgentRegistry::new()))
            .await
    }
}
