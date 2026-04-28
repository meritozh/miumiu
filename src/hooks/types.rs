#[derive(Debug, Clone)]
pub struct HookRegistration {
    pub id: String,
    pub event_name: String,
    pub phase: HookPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPhase {
    Before,
    After,
}

#[derive(Debug, Clone)]
pub struct BeforeHookResult {
    pub cancelled: bool,
    pub reason: Option<String>,
    pub modified_payload: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct HookEvent {
    pub name: String,
    pub payload: serde_json::Value,
}
