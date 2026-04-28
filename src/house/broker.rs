use crate::hooks::engine::HookEngine;
use crate::house::types::{HousePolicy, TicketRequest, TicketResult};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

pub struct House {
    policies: HashMap<String, HousePolicy>,
    hook_engine: Arc<HookEngine>,
}

impl House {
    pub fn new(policies: Vec<HousePolicy>, hook_engine: Arc<HookEngine>) -> Self {
        let policy_map: HashMap<String, HousePolicy> = policies
            .into_iter()
            .map(|p| (p.agent_type.clone(), p))
            .collect();
        Self {
            policies: policy_map,
            hook_engine,
        }
    }

    pub async fn request_ticket(&self, request: &TicketRequest) -> TicketResult {
        let request_json = serde_json::to_value(request).unwrap_or(serde_json::Value::Null);

        let before_result = self
            .hook_engine
            .emit_before("house:request", &request_json)
            .await;

        if before_result.cancelled {
            let deny_payload = serde_json::json!({
                "request": request_json,
                "reason": before_result.reason,
            });
            self.hook_engine.emit("house:deny", &deny_payload).await;
            return TicketResult::Denied {
                reason: before_result
                    .reason
                    .unwrap_or_else(|| "cancelled by before hook".to_string()),
            };
        }

        let policy = match self.policies.get(&request.agent_type) {
            Some(p) => p,
            None => {
                let reason = format!(
                    "no policy found for agent type '{}'",
                    request.agent_type
                );
                self.hook_engine
                    .emit("house:request", &request_json)
                    .await;
                let deny_payload = serde_json::json!({
                    "request": request_json,
                    "reason": &reason,
                });
                self.hook_engine.emit("house:deny", &deny_payload).await;
                return TicketResult::Denied { reason };
            }
        };

        let allowed: HashSet<&String> = policy.allowed_domains.iter().collect();
        if !allowed.contains(&request.domain) {
            let reason = format!(
                "domain '{}' not allowed for agent type '{}'",
                request.domain, request.agent_type
            );
            self.hook_engine
                .emit("house:request", &request_json)
                .await;
            let deny_payload = serde_json::json!({
                "request": request_json,
                "reason": &reason,
            });
            self.hook_engine.emit("house:deny", &deny_payload).await;
            return TicketResult::Denied { reason };
        }

        self.hook_engine
            .emit("house:request", &request_json)
            .await;
        self.hook_engine
            .emit("house:grant", &request_json)
            .await;
        TicketResult::Granted {
            ticket_id: Uuid::new_v4().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::types::{BeforeHookResult, HookPhase};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_policy(agent_type: &str, domains: &[&str]) -> HousePolicy {
        HousePolicy {
            agent_type: agent_type.to_string(),
            allowed_domains: domains.iter().map(|d| d.to_string()).collect(),
            max_tickets_per_turn: None,
        }
    }

    fn make_request(agent_type: &str, domain: &str) -> TicketRequest {
        TicketRequest {
            agent_type: agent_type.to_string(),
            domain: domain.to_string(),
            scope: None,
        }
    }

    #[tokio::test]
    async fn test_request_ticket_granted() {
        let engine = Arc::new(HookEngine::new());
        let policies = vec![make_policy("main", &["read", "write"])];
        let house = House::new(policies, engine);
        let result = house.request_ticket(&make_request("main", "read")).await;
        match result {
            TicketResult::Granted { ticket_id } => {
                assert!(!ticket_id.is_empty());
            }
            _ => panic!("expected granted, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_request_ticket_denied_no_policy() {
        let engine = Arc::new(HookEngine::new());
        let house = House::new(vec![], engine);
        let result = house
            .request_ticket(&make_request("unknown", "read"))
            .await;
        match result {
            TicketResult::Denied { reason } => {
                assert!(reason.contains("no policy found"));
            }
            _ => panic!("expected denied, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_request_ticket_denied_domain_not_allowed() {
        let engine = Arc::new(HookEngine::new());
        let policies = vec![make_policy("main", &["read"])];
        let house = House::new(policies, engine);
        let result = house
            .request_ticket(&make_request("main", "shell"))
            .await;
        match result {
            TicketResult::Denied { reason } => {
                assert!(reason.contains("not allowed"));
            }
            _ => panic!("expected denied, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_request_ticket_denied_by_before_hook() {
        let engine = Arc::new(HookEngine::new());
        engine
            .on(
                "house:request",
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
        let policies = vec![make_policy("main", &["read"])];
        let house = House::new(policies, engine);
        let result = house
            .request_ticket(&make_request("main", "read"))
            .await;
        match result {
            TicketResult::Denied { reason } => {
                assert_eq!(reason, "blocked");
            }
            _ => panic!("expected denied, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_house_emits_grant_event() {
        let engine = Arc::new(HookEngine::new());
        let grant_count = Arc::new(AtomicUsize::new(0));
        let gc = grant_count.clone();
        engine
            .on(
                "house:grant",
                HookPhase::After,
                Box::new(move |_| {
                    gc.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            )
            .await;
        let policies = vec![make_policy("main", &["read"])];
        let house = House::new(policies, engine);
        house.request_ticket(&make_request("main", "read")).await;
        assert_eq!(grant_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_house_emits_deny_event() {
        let engine = Arc::new(HookEngine::new());
        let deny_count = Arc::new(AtomicUsize::new(0));
        let dc = deny_count.clone();
        engine
            .on(
                "house:deny",
                HookPhase::After,
                Box::new(move |_| {
                    dc.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            )
            .await;
        let house = House::new(vec![], engine);
        house
            .request_ticket(&make_request("unknown", "read"))
            .await;
        assert_eq!(deny_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_house_no_deny_grant_on_before_hook_cancel() {
        let engine = Arc::new(HookEngine::new());
        let grant_count = Arc::new(AtomicUsize::new(0));
        let deny_count = Arc::new(AtomicUsize::new(0));
        let gc = grant_count.clone();
        let dc = deny_count.clone();
        engine
            .on(
                "house:grant",
                HookPhase::After,
                Box::new(move |_| {
                    gc.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            )
            .await;
        engine
            .on(
                "house:deny",
                HookPhase::After,
                Box::new(move |_| {
                    dc.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            )
            .await;
        engine
            .on(
                "house:request",
                HookPhase::Before,
                Box::new(|_| {
                    Some(BeforeHookResult {
                        cancelled: true,
                        reason: Some("nope".to_string()),
                        modified_payload: None,
                    })
                }),
            )
            .await;
        let policies = vec![make_policy("main", &["read"])];
        let house = House::new(policies, engine);
        house.request_ticket(&make_request("main", "read")).await;
        assert_eq!(grant_count.load(Ordering::SeqCst), 0);
        assert_eq!(deny_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_multiple_agent_types() {
        let engine = Arc::new(HookEngine::new());
        let policies = vec![
            make_policy("main", &["read", "write", "shell"]),
            make_policy("subagent", &["read"]),
        ];
        let house = House::new(policies, engine);

        let r1 = house.request_ticket(&make_request("main", "shell")).await;
        assert!(matches!(r1, TicketResult::Granted { .. }));

        let r2 = house
            .request_ticket(&make_request("subagent", "shell"))
            .await;
        assert!(matches!(r2, TicketResult::Denied { .. }));

        let r3 = house
            .request_ticket(&make_request("subagent", "read"))
            .await;
        assert!(matches!(r3, TicketResult::Granted { .. }));
    }
}
