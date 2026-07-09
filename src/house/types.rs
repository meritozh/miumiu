use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HousePolicy {
    pub agent_type: String,
    pub allowed_domains: Vec<String>,
    pub max_tickets_per_turn: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TicketRequest {
    pub agent_type: String,
    pub domain: String,
    pub scope: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TicketResult {
    Granted { ticket_id: String },
    Denied { reason: String },
}
