use crate::run::ToolCallEntry;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatTurnEntry {
    pub turn_id: String,
    pub session_id: String,
    pub status: String,
    pub error: Option<String>,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentLogs {
    pub turns: Vec<ChatTurnEntry>,
    pub tools: Vec<ToolCallEntry>,
}
