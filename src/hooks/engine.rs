use crate::hooks::types::{BeforeHookResult, HookPhase};
use std::collections::HashMap;
use tokio::sync::RwLock;
use uuid::Uuid;

type HookHandler =
    Box<dyn Fn(&serde_json::Value) -> Option<BeforeHookResult> + Send + Sync>;
type ErrorHandler = Box<dyn Fn(String) + Send + Sync>;

struct HookEntry {
    #[allow(dead_code)]
    id: String,
    phase: HookPhase,
    handler: HookHandler,
}

pub struct HookEngine {
    hooks: RwLock<HashMap<String, Vec<HookEntry>>>,
    error_handler: RwLock<Option<ErrorHandler>>,
}

impl HookEngine {
    pub fn new() -> Self {
        Self {
            hooks: RwLock::new(HashMap::new()),
            error_handler: RwLock::new(None),
        }
    }

    pub async fn on(
        &self,
        event_name: &str,
        phase: HookPhase,
        handler: HookHandler,
    ) -> String {
        let id = format!("hook_{}", Uuid::new_v4());
        let mut hooks = self.hooks.write().await;
        hooks
            .entry(event_name.to_string())
            .or_default()
            .push(HookEntry {
                id: id.clone(),
                phase,
                handler,
            });
        id
    }

    pub async fn off(&self, id: &str) {
        let mut hooks = self.hooks.write().await;
        for entries in hooks.values_mut() {
            entries.retain(|entry| entry.id != id);
        }
    }

    pub async fn emit(&self, event_name: &str, payload: &serde_json::Value) {
        let hooks = self.hooks.read().await;
        let entries = match hooks.get(event_name) {
            Some(e) => e,
            None => return,
        };
        for entry in entries {
            if entry.phase != HookPhase::After {
                continue;
            }
            let _ = (entry.handler)(payload);
        }
    }

    pub async fn emit_before(
        &self,
        event_name: &str,
        payload: &serde_json::Value,
    ) -> BeforeHookResult {
        let mut current = payload.clone();
        let hooks = self.hooks.read().await;

        if let Some(entries) = hooks.get(event_name) {
            for entry in entries {
                if entry.phase != HookPhase::Before {
                    continue;
                }
                match (entry.handler)(&current) {
                    Some(result) => {
                        if result.cancelled {
                            return result;
                        }
                        if let Some(modified) = result.modified_payload {
                            current = modified;
                        }
                    }
                    None => {}
                }
            }
        }

        BeforeHookResult {
            cancelled: false,
            reason: None,
            modified_payload: None,
        }
    }

    pub async fn set_error_handler(&self, handler: ErrorHandler) {
        let mut eh = self.error_handler.write().await;
        *eh = Some(handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn test_on_returns_unique_ids() {
        let engine = HookEngine::new();
        let id1 = engine
            .on("test:event", HookPhase::After, Box::new(|_| None))
            .await;
        let id2 = engine
            .on("test:event", HookPhase::After, Box::new(|_| None))
            .await;
        assert!(!id1.is_empty());
        assert!(!id2.is_empty());
        assert_ne!(id1, id2);
        assert!(id1.starts_with("hook_"));
        assert!(id2.starts_with("hook_"));
    }

    #[tokio::test]
    async fn test_off_removes_handler() {
        let engine = HookEngine::new();
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = called.clone();
        let id = engine
            .on(
                "test:event",
                HookPhase::After,
                Box::new(move |_| {
                    called_clone.store(true, Ordering::SeqCst);
                    None
                }),
            )
            .await;

        engine.off(&id).await;
        engine
            .emit("test:event", &serde_json::json!({}))
            .await;
        assert!(!called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_emit_fires_after_handlers() {
        let engine = HookEngine::new();
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = called.clone();
        engine
            .on(
                "test:event",
                HookPhase::After,
                Box::new(move |_| {
                    called_clone.store(true, Ordering::SeqCst);
                    None
                }),
            )
            .await;

        engine
            .emit("test:event", &serde_json::json!({}))
            .await;
        assert!(called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_emit_does_not_fire_before_handlers() {
        let engine = HookEngine::new();
        let before_called = Arc::new(AtomicBool::new(false));
        let before_called_clone = before_called.clone();
        engine
            .on(
                "test:event",
                HookPhase::Before,
                Box::new(move |_| {
                    before_called_clone.store(true, Ordering::SeqCst);
                    None
                }),
            )
            .await;

        engine
            .emit("test:event", &serde_json::json!({}))
            .await;
        assert!(!before_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_emit_before_returns_not_cancelled_when_no_handlers() {
        let engine = HookEngine::new();
        let result = engine
            .emit_before("test:event", &serde_json::json!({}))
            .await;
        assert!(!result.cancelled);
        assert!(result.reason.is_none());
        assert!(result.modified_payload.is_none());
    }

    #[tokio::test]
    async fn test_emit_before_cancellation() {
        let engine = HookEngine::new();
        engine
            .on(
                "test:event",
                HookPhase::Before,
                Box::new(|_| {
                    Some(BeforeHookResult {
                        cancelled: true,
                        reason: Some("blocked".to_string()),
                        modified_payload: None,
                    })
                }),
            )
            .await;

        let result = engine
            .emit_before("test:event", &serde_json::json!({}))
            .await;
        assert!(result.cancelled);
        assert_eq!(result.reason, Some("blocked".to_string()));
    }

    #[tokio::test]
    async fn test_emit_before_modifies_payload_for_subsequent_handlers() {
        let engine = HookEngine::new();
        let saw_modified = Arc::new(AtomicBool::new(false));
        let saw_modified_clone = saw_modified.clone();

        engine
            .on(
                "test:event",
                HookPhase::Before,
                Box::new(|_| {
                    Some(BeforeHookResult {
                        cancelled: false,
                        reason: None,
                        modified_payload: Some(serde_json::json!({"modified": true})),
                    })
                }),
            )
            .await;

        engine
            .on(
                "test:event",
                HookPhase::Before,
                Box::new(move |payload| {
                    if payload.get("modified").and_then(|v| v.as_bool()) == Some(true) {
                        saw_modified_clone.store(true, Ordering::SeqCst);
                    }
                    None
                }),
            )
            .await;

        let result = engine
            .emit_before("test:event", &serde_json::json!({"original": true}))
            .await;
        assert!(!result.cancelled);
        assert!(saw_modified.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_emit_before_stops_on_cancel() {
        let engine = HookEngine::new();
        let second_called = Arc::new(AtomicBool::new(false));
        let second_called_clone = second_called.clone();

        engine
            .on(
                "test:event",
                HookPhase::Before,
                Box::new(|_| {
                    Some(BeforeHookResult {
                        cancelled: true,
                        reason: Some("stop".to_string()),
                        modified_payload: None,
                    })
                }),
            )
            .await;

        engine
            .on(
                "test:event",
                HookPhase::Before,
                Box::new(move |_| {
                    second_called_clone.store(true, Ordering::SeqCst);
                    None
                }),
            )
            .await;

        let result = engine
            .emit_before("test:event", &serde_json::json!({}))
            .await;
        assert!(result.cancelled);
        assert_eq!(result.reason, Some("stop".to_string()));
        assert!(!second_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_emit_before_does_not_fire_after_handlers() {
        let engine = HookEngine::new();
        let after_called = Arc::new(AtomicBool::new(false));
        let after_called_clone = after_called.clone();
        engine
            .on(
                "test:event",
                HookPhase::After,
                Box::new(move |_| {
                    after_called_clone.store(true, Ordering::SeqCst);
                    None
                }),
            )
            .await;

        engine
            .emit_before("test:event", &serde_json::json!({}))
            .await;
        assert!(!after_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_set_error_handler_does_not_panic() {
        let engine = HookEngine::new();
        engine.set_error_handler(Box::new(|_err| {})).await;
    }

    #[tokio::test]
    async fn test_multiple_handlers_same_event() {
        let engine = HookEngine::new();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c1 = count.clone();
        let c2 = count.clone();

        engine
            .on(
                "evt",
                HookPhase::After,
                Box::new(move |_| {
                    c1.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            )
            .await;
        engine
            .on(
                "evt",
                HookPhase::After,
                Box::new(move |_| {
                    c2.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            )
            .await;

        engine.emit("evt", &serde_json::json!({})).await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_emit_noop_for_unknown_event() {
        let engine = HookEngine::new();
        engine
            .emit("nonexistent:event", &serde_json::json!({}))
            .await;
        let result = engine
            .emit_before("nonexistent:event", &serde_json::json!({}))
            .await;
        assert!(!result.cancelled);
    }
}
