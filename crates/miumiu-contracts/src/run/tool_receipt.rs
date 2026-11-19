use miumiu_core::tool::{MemoryExposureContract, ToolEffectContract, ToolOutcome};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallEntry {
    pub tool_call_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub tool_name: String,
    pub effect_contract: ToolEffectContract,
    #[serde(default)]
    pub memory_exposure: MemoryExposureContract,
    pub arguments_json: Option<String>,
    pub result_json: Option<String>,
    pub status: String,
    pub outcome: Option<ToolOutcome>,
    pub error: Option<String>,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
}
