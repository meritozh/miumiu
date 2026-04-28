use crate::broker::broker::TaskBroker;
use crate::broker::types::{TaskRecord, TaskState};
use std::sync::Arc;

#[derive(Debug, Clone, serde::Serialize)]
pub struct HealthStatus {
    pub status: String,
    pub running_agents: usize,
    pub pending_tasks: usize,
    pub stuck_tasks: usize,
    pub errored_agents: usize,
    pub timestamp: i64,
}

pub struct Supervisor {
    broker: Arc<TaskBroker>,
    stuck_timeout_ms: i64,
}

impl Supervisor {
    pub fn new(broker: Arc<TaskBroker>, stuck_timeout_ms: i64) -> Self {
        Self {
            broker,
            stuck_timeout_ms,
        }
    }

    pub async fn get_health(&self) -> HealthStatus {
        let now = chrono::Utc::now().timestamp_millis();
        let pending = self.broker.list_by_state(TaskState::Created).await;
        let stuck = self.detect_stuck().await;

        let status = if !stuck.is_empty() { "warning" } else { "ok" };

        HealthStatus {
            status: status.to_string(),
            running_agents: 0,
            pending_tasks: pending.len(),
            stuck_tasks: stuck.len(),
            errored_agents: 0,
            timestamp: now,
        }
    }

    pub async fn detect_stuck(&self) -> Vec<TaskRecord> {
        let now = chrono::Utc::now().timestamp_millis();
        let dispatched = self.broker.list_by_state(TaskState::Dispatched).await;
        let in_progress = self.broker.list_by_state(TaskState::InProgress).await;
        dispatched
            .iter()
            .chain(in_progress.iter())
            .filter(|t| {
                t.dispatched_at
                    .map(|d| now - d > self.stuck_timeout_ms)
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    pub async fn recover_stuck(&self) -> usize {
        let stuck = self.detect_stuck().await;
        let count = stuck.len();
        for task in &stuck {
            self.broker.fail(&task.id, "stuck task timed out").await;
        }
        count
    }
}
