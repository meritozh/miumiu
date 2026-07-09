use crate::house::types::{HousePolicy, TicketRequest, TicketResult};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::RwLock;
use tokio::sync::Mutex;
use uuid::Uuid;

pub struct House {
    policies: RwLock<HashMap<String, HousePolicy>>,
    /// Count of tickets granted per (agent_type, turn_id) pair. Used to
    /// enforce `max_tickets_per_turn`.
    turn_ticket_counts: Mutex<HashMap<(String, String), u32>>,
}

impl House {
    pub fn new(policies: Vec<HousePolicy>) -> Self {
        let policy_map: HashMap<String, HousePolicy> = policies
            .into_iter()
            .map(|p| (p.agent_type.clone(), p))
            .collect();
        Self {
            policies: RwLock::new(policy_map),
            turn_ticket_counts: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_arc(policies: Vec<HousePolicy>) -> Arc<Self> {
        Arc::new(Self::new(policies))
    }

    /// Replace all policies at runtime (e.g. after config hot-reload).
    pub fn reload_policies(&self, policies: Vec<HousePolicy>) {
        let policy_map: HashMap<String, HousePolicy> = policies
            .into_iter()
            .map(|p| (p.agent_type.clone(), p))
            .collect();
        *self
            .policies
            .write()
            .unwrap_or_else(|e| e.into_inner()) = policy_map;
    }

    pub async fn request_ticket(&self, request: &TicketRequest) -> TicketResult {
        // Extract everything we need from the policy, then drop the read guard
        // before any await points so the future remains Send.
        let (max_tickets, allowed_domains) = {
            let policies = self.policies.read().unwrap_or_else(|e| e.into_inner());
            let policy = match policies.get(&request.agent_type) {
                Some(p) => p,
                None => {
                    let reason = format!(
                        "no policy found for agent type '{}'",
                        request.agent_type
                    );
                    tracing::warn!(
                        agent_type = %request.agent_type,
                        domain = %request.domain,
                        "house ticket denied: {reason}"
                    );
                    return TicketResult::Denied { reason };
                }
            };
            (
                policy.max_tickets_per_turn,
                policy.allowed_domains.clone(),
            )
        };

        let allowed: HashSet<&String> = allowed_domains.iter().collect();
        if !allowed.contains(&request.domain) {
            let reason = format!(
                "domain '{}' not allowed for agent type '{}'",
                request.domain, request.agent_type
            );
            tracing::warn!(
                agent_type = %request.agent_type,
                domain = %request.domain,
                "house ticket denied: {reason}"
            );
            return TicketResult::Denied { reason };
        }

        // Enforce max_tickets_per_turn when a turn_id is provided and the
        // policy sets a limit.
        if let (Some(max), Some(turn_id)) = (max_tickets, &request.turn_id) {
            let mut counts = self.turn_ticket_counts.lock().await;
            let key = (request.agent_type.clone(), turn_id.clone());
            let count = counts.entry(key).or_insert(0);
            if *count >= max {
                let reason = format!(
                    "ticket limit reached for agent type '{}' in turn '{turn_id}' ({max} max)",
                    request.agent_type
                );
                tracing::warn!(
                    agent_type = %request.agent_type,
                    domain = %request.domain,
                    turn_id = %turn_id,
                    "house ticket denied: {reason}"
                );
                return TicketResult::Denied { reason };
            }
            *count += 1;
        }

        TicketResult::Granted {
            ticket_id: Uuid::new_v4().to_string(),
        }
    }

    /// Release all ticket counters for the given turn. Call this when a turn
    /// ends to prevent unbounded memory growth.
    pub async fn end_turn(&self, agent_type: &str, turn_id: &str) {
        let mut counts = self.turn_ticket_counts.lock().await;
        counts.remove(&(agent_type.to_string(), turn_id.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            turn_id: None,
        }
    }

    #[tokio::test]
    async fn test_request_ticket_granted() {
        let house = House::new(vec![make_policy("main", &["read", "write"])]);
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
        let house = House::new(vec![]);
        let result = house.request_ticket(&make_request("unknown", "read")).await;
        match result {
            TicketResult::Denied { reason } => {
                assert!(reason.contains("no policy found"));
            }
            _ => panic!("expected denied, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_request_ticket_denied_domain_not_allowed() {
        let house = House::new(vec![make_policy("main", &["read"])]);
        let result = house.request_ticket(&make_request("main", "shell")).await;
        match result {
            TicketResult::Denied { reason } => {
                assert!(reason.contains("not allowed"));
            }
            _ => panic!("expected denied, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_multiple_agent_types() {
        let house = House::new(vec![
            make_policy("main", &["read", "write", "shell"]),
            make_policy("subagent", &["read"]),
        ]);

        let r1 = house.request_ticket(&make_request("main", "shell")).await;
        assert!(matches!(r1, TicketResult::Granted { .. }));

        let r2 = house.request_ticket(&make_request("subagent", "shell")).await;
        assert!(matches!(r2, TicketResult::Denied { .. }));

        let r3 = house.request_ticket(&make_request("subagent", "read")).await;
        assert!(matches!(r3, TicketResult::Granted { .. }));
    }

    #[tokio::test]
    async fn test_max_tickets_per_turn_enforced() {
        let mut policy = make_policy("main", &["read"]);
        policy.max_tickets_per_turn = Some(2);
        let house = House::new(vec![policy]);

        let req = |turn: &str| TicketRequest {
            agent_type: "main".to_string(),
            domain: "read".to_string(),
            scope: None,
            turn_id: Some(turn.to_string()),
        };

        // First two tickets in turn "t1" should be granted.
        assert!(matches!(
            house.request_ticket(&req("t1")).await,
            TicketResult::Granted { .. }
        ));
        assert!(matches!(
            house.request_ticket(&req("t1")).await,
            TicketResult::Granted { .. }
        ));

        // Third ticket in the same turn should be denied.
        match house.request_ticket(&req("t1")).await {
            TicketResult::Denied { reason } => {
                assert!(reason.contains("ticket limit reached"));
            }
            other => panic!("expected denied, got {other:?}"),
        }

        // A different turn should still get tickets (separate counter).
        assert!(matches!(
            house.request_ticket(&req("t2")).await,
            TicketResult::Granted { .. }
        ));

        // After ending turn "t1", it should be allowed again.
        house.end_turn("main", "t1").await;
        assert!(matches!(
            house.request_ticket(&req("t1")).await,
            TicketResult::Granted { .. }
        ));
    }

    #[tokio::test]
    async fn test_max_tickets_no_turn_id_skips_limit() {
        let mut policy = make_policy("main", &["read"]);
        policy.max_tickets_per_turn = Some(1);
        let house = House::new(vec![policy]);

        // Without turn_id, the limit is not enforced (no way to track).
        for _ in 0..5 {
            assert!(matches!(
                house.request_ticket(&make_request("main", "read")).await,
                TicketResult::Granted { .. }
            ));
        }
    }
}
