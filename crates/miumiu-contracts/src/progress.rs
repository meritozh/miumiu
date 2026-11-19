//! Process-scoped snapshots and live events for background tasks and child agents.
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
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

pub trait TaskProgress: Send + Sync {
    fn snapshot(&self) -> Vec<TaskInfo>;
    fn subscribe(&self) -> broadcast::Receiver<TaskEvent>;
}
pub const TASK_PROGRESS: nucleus_core::ServiceKey<dyn TaskProgress> =
    nucleus_core::ServiceKey::new("miumiu/task-progress");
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

pub trait SubagentProgress: Send + Sync {
    fn snapshot(&self) -> Vec<SubAgentInfo>;
    fn subscribe(&self) -> broadcast::Receiver<SubAgentEvent>;
}
pub const SUBAGENT_PROGRESS: nucleus_core::ServiceKey<dyn SubagentProgress> =
    nucleus_core::ServiceKey::new("miumiu/subagent-progress");
