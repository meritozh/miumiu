use crate::broker::types::{CreateTaskInput, TaskRecord, TaskState};
use crate::hooks::engine::HookEngine;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct TaskBroker {
    tasks: RwLock<HashMap<String, TaskRecord>>,
    hook_engine: Arc<HookEngine>,
}

impl TaskBroker {
    pub fn new(hook_engine: Arc<HookEngine>) -> Self {
        Self {
            tasks: RwLock::new(HashMap::new()),
            hook_engine,
        }
    }

    pub async fn create(&self, input: CreateTaskInput) -> TaskRecord {
        let task = TaskRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name: input.name,
            priority: input.priority,
            payload: input.payload,
            state: TaskState::Created,
            created_at: chrono::Utc::now().timestamp_millis(),
            dispatched_at: None,
            completed_at: None,
            result: None,
            error: None,
            progress: None,
            retries: 0,
        };
        self.tasks
            .write()
            .await
            .insert(task.id.clone(), task.clone());
        let payload = serde_json::to_value(&task).unwrap_or_default();
        self.hook_engine.emit("task:create", &payload).await;
        task
    }

    pub async fn dispatch_next(&self) -> Option<TaskRecord> {
        let mut tasks = self.tasks.write().await;
        let mut best_id: Option<String> = None;
        let mut best_priority = i32::MIN;
        for task in tasks.values() {
            if task.state != TaskState::Created {
                continue;
            }
            if task.priority > best_priority {
                best_priority = task.priority;
                best_id = Some(task.id.clone());
            }
        }
        if let Some(id) = best_id {
            let task = tasks.get_mut(&id).unwrap();
            task.state = TaskState::Dispatched;
            task.dispatched_at = Some(chrono::Utc::now().timestamp_millis());
            let record = task.clone();
            let payload = serde_json::to_value(&record).unwrap_or_default();
            drop(tasks);
            self.hook_engine.emit("task:dispatch", &payload).await;
            Some(record)
        } else {
            None
        }
    }

    pub async fn progress(&self, id: &str, progress: serde_json::Value) {
        let mut tasks = self.tasks.write().await;
        if let Some(task) = tasks.get_mut(id) {
            task.state = TaskState::InProgress;
            task.progress = Some(progress);
            let payload = serde_json::to_value(&*task).unwrap_or_default();
            drop(tasks);
            self.hook_engine.emit("task:progress", &payload).await;
        }
    }

    pub async fn complete(&self, id: &str, result: serde_json::Value) {
        let mut tasks = self.tasks.write().await;
        if let Some(task) = tasks.get_mut(id) {
            task.state = TaskState::Complete;
            task.completed_at = Some(chrono::Utc::now().timestamp_millis());
            task.result = Some(result);
            let payload = serde_json::to_value(&*task).unwrap_or_default();
            drop(tasks);
            self.hook_engine.emit("task:complete", &payload).await;
        }
    }

    pub async fn fail(&self, id: &str, error: &str) {
        let mut tasks = self.tasks.write().await;
        if let Some(task) = tasks.get_mut(id) {
            task.state = TaskState::Failed;
            task.completed_at = Some(chrono::Utc::now().timestamp_millis());
            task.error = Some(error.to_string());
            let payload = serde_json::to_value(&*task).unwrap_or_default();
            drop(tasks);
            self.hook_engine.emit("task:fail", &payload).await;
        }
    }

    pub async fn cancel(&self, id: &str) {
        let mut tasks = self.tasks.write().await;
        if let Some(task) = tasks.get_mut(id) {
            task.state = TaskState::Cancelled;
            task.completed_at = Some(chrono::Utc::now().timestamp_millis());
        }
    }

    pub async fn get(&self, id: &str) -> Option<TaskRecord> {
        let tasks = self.tasks.read().await;
        tasks.get(id).cloned()
    }

    pub async fn list_by_state(&self, state: TaskState) -> Vec<TaskRecord> {
        let tasks = self.tasks.read().await;
        tasks
            .values()
            .filter(|t| t.state == state)
            .cloned()
            .collect()
    }
}
