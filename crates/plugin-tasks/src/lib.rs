//! In-memory broker for background work miumiu kicks off outside the
//! foreground chat turn. Producers (memory dream cycle, shell
//! work, MCP calls, future workflow runs) submit tasks and report progress
//! through a `TaskHandle`; consumers (the TUI right panel today, future HTTP
//! endpoints) read snapshots and subscribe to a broadcast stream.
//!
//! Mirrors `Agent::subscribe()` so the TUI plumbing is symmetric.
//!
//! Also owns the `miumiu.tasks` nucleus `Plugin` and the
//! `ServiceKey<TaskBroker>` that the rest of the workspace uses to look the
//! shared broker up from the nucleus `Context`.

use std::sync::{Arc, Mutex};

use nucleus_core::{Context, Plugin, ServiceKey};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

/// Service key under which the shared [`TaskBroker`] is registered.
pub const TASKS: ServiceKey<TaskBroker> = ServiceKey::new("miumiu/tasks");

const SNAPSHOT_CAP: usize = 64;
const CHANNEL_CAP: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Shell,
    MemoryDream,
    Mcp,
    Workflow,
    Other(String),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: String,
    pub kind: TaskKind,
    pub label: String,
    pub status: TaskStatus,
    pub started_at_ts: i64,
    pub finished_at_ts: Option<i64>,
    pub progress: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TaskEvent {
    Started(TaskInfo),
    Progress {
        id: String,
        message: String,
    },
    Finished {
        id: String,
        status: TaskStatus,
        error: Option<String>,
    },
}

pub struct TaskBroker {
    inner: Mutex<Vec<TaskInfo>>,
    tx: broadcast::Sender<TaskEvent>,
}

impl TaskBroker {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAP);
        Self {
            inner: Mutex::new(Vec::new()),
            tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TaskEvent> {
        self.tx.subscribe()
    }

    /// Newest-first snapshot of current tasks (running entries on top, then
    /// recently finished entries).
    pub fn snapshot(&self) -> Vec<TaskInfo> {
        self.inner
            .lock()
            .expect("task broker mutex poisoned")
            .clone()
    }

    /// Begin a new task. The returned handle is the producer's lifeline — call
    /// `progress`, `finish_ok`, or `finish_err` on it. Dropping it without
    /// calling a finish method marks the task as failed.
    pub fn submit(self: &Arc<Self>, kind: TaskKind, label: impl Into<String>) -> TaskHandle {
        let info = TaskInfo {
            id: Uuid::new_v4().to_string(),
            kind,
            label: label.into(),
            status: TaskStatus::Running,
            started_at_ts: chrono::Utc::now().timestamp_millis(),
            finished_at_ts: None,
            progress: None,
            error: None,
        };

        {
            let mut guard = self.inner.lock().expect("task broker mutex poisoned");
            guard.insert(0, info.clone());
            evict_overflow(&mut guard);
        }

        let _ = self.tx.send(TaskEvent::Started(info.clone()));

        TaskHandle {
            id: info.id,
            broker: Arc::clone(self),
            consumed: false,
        }
    }

    fn record_progress(&self, id: &str, message: &str) {
        {
            let mut guard = self.inner.lock().expect("task broker mutex poisoned");
            if let Some(entry) = guard.iter_mut().find(|entry| entry.id == id) {
                entry.progress = Some(message.to_string());
            }
        }
        let _ = self.tx.send(TaskEvent::Progress {
            id: id.to_string(),
            message: message.to_string(),
        });
    }

    fn record_finish(&self, id: &str, status: TaskStatus, error: Option<String>) {
        {
            let mut guard = self.inner.lock().expect("task broker mutex poisoned");
            if let Some(entry) = guard.iter_mut().find(|entry| entry.id == id) {
                entry.status = status;
                entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                entry.progress = None;
                entry.error = error.clone();
            }
            evict_overflow(&mut guard);
        }
        let _ = self.tx.send(TaskEvent::Finished {
            id: id.to_string(),
            status,
            error,
        });
    }
}

impl Default for TaskBroker {
    fn default() -> Self {
        Self::new()
    }
}

/// Drop oldest finished entries when the snapshot exceeds `SNAPSHOT_CAP`.
/// Running entries are preserved regardless of cap so producers can always
/// report progress; if every entry is running, the cap is allowed to be
/// exceeded (this should never happen in practice).
fn evict_overflow(entries: &mut Vec<TaskInfo>) {
    while entries.len() > SNAPSHOT_CAP {
        let position = entries
            .iter()
            .rposition(|entry| !matches!(entry.status, TaskStatus::Running));
        match position {
            Some(idx) => {
                entries.remove(idx);
            }
            None => break,
        }
    }
}

/// Producer-side handle. Holds an `Arc<TaskBroker>` so finish-on-drop works
/// without a separate channel.
pub struct TaskHandle {
    id: String,
    broker: Arc<TaskBroker>,
    consumed: bool,
}

impl TaskHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn progress(&self, message: impl Into<String>) {
        self.broker.record_progress(&self.id, &message.into());
    }

    pub fn finish_ok(mut self) {
        self.consumed = true;
        self.broker
            .record_finish(&self.id, TaskStatus::Completed, None);
    }

    pub fn finish_err(mut self, error: impl Into<String>) {
        self.consumed = true;
        self.broker
            .record_finish(&self.id, TaskStatus::Failed, Some(error.into()));
    }
}

impl Drop for TaskHandle {
    fn drop(&mut self) {
        if !self.consumed {
            self.broker.record_finish(
                &self.id,
                TaskStatus::Failed,
                Some("task handle dropped without completion".to_string()),
            );
        }
    }
}

/// Nucleus plugin that installs a fresh [`TaskBroker`] under [`TASKS`].
pub struct TaskRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for TaskRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.tasks"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(TASKS, Arc::new(TaskBroker::new())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_broker() -> Arc<TaskBroker> {
        Arc::new(TaskBroker::new())
    }

    #[tokio::test]
    async fn submit_emits_started_event() {
        let broker = fresh_broker();
        let mut rx = broker.subscribe();

        let handle = broker.submit(TaskKind::Shell, "cargo test");
        let event = rx.recv().await.unwrap();

        match event {
            TaskEvent::Started(info) => {
                assert_eq!(info.label, "cargo test");
                assert_eq!(info.status, TaskStatus::Running);
                assert!(matches!(info.kind, TaskKind::Shell));
                assert_eq!(info.id, handle.id());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn progress_then_finish_ok_updates_snapshot() {
        let broker = fresh_broker();
        let handle = broker.submit(TaskKind::MemoryDream, "dream cycle");
        handle.progress("scanning recent turns");
        handle.finish_ok();

        let snap = broker.snapshot();
        assert_eq!(snap.len(), 1);
        let task = &snap[0];
        assert_eq!(task.status, TaskStatus::Completed);
        assert!(task.finished_at_ts.is_some());
        assert!(task.progress.is_none());
        assert!(task.error.is_none());
    }

    #[tokio::test]
    async fn finish_err_records_error() {
        let broker = fresh_broker();
        let handle = broker.submit(TaskKind::Mcp, "mcp.list_tools");
        handle.finish_err("connection refused");

        let snap = broker.snapshot();
        assert_eq!(snap[0].status, TaskStatus::Failed);
        assert_eq!(snap[0].error.as_deref(), Some("connection refused"));
    }

    #[tokio::test]
    async fn dropped_handle_marks_failed() {
        let broker = fresh_broker();
        let mut rx = broker.subscribe();
        {
            let _h = broker.submit(TaskKind::Other("smoke".into()), "soon dropped");
            // _h goes out of scope here without finish_ok/err.
        }

        // Drain: Started then Finished{Failed}.
        let _ = rx.recv().await.unwrap();
        match rx.recv().await.unwrap() {
            TaskEvent::Finished { status, error, .. } => {
                assert_eq!(status, TaskStatus::Failed);
                assert!(error.unwrap().contains("dropped"));
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn snapshot_is_newest_first() {
        let broker = fresh_broker();
        let a = broker.submit(TaskKind::Shell, "first");
        let b = broker.submit(TaskKind::Shell, "second");
        let snap = broker.snapshot();
        assert_eq!(snap[0].label, "second");
        assert_eq!(snap[1].label, "first");
        a.finish_ok();
        b.finish_ok();
    }

    #[tokio::test]
    async fn snapshot_cap_evicts_finished_entries() {
        let broker = fresh_broker();
        for i in 0..(SNAPSHOT_CAP + 10) {
            let h = broker.submit(TaskKind::Other("bulk".into()), format!("task-{i}"));
            h.finish_ok();
        }
        let snap = broker.snapshot();
        assert!(snap.len() <= SNAPSHOT_CAP);
    }
}
