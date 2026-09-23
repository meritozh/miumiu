// Moved to miumiu-contracts (Phase 1 — break agent↔llm cycle;
// Phase 2 — shared LLM config/routing/model data so plugin-config can depend
// on contracts instead of the root package; Phase 3a — ChatRequest /
// AssistantMessage / ToolCall wire types so plugin-llm and provider crates can
// name them without depending on the root package). Re-exported here so
// existing `crate::llm::types::*` paths keep working.
pub use miumiu_contracts::llm::{
    content_parts_text, load_llm_config, AgentTool, AssistantMessage, Capabilities,
    ChatContentPart, ChatMessage, ChatRequest, Cost, ImageSource, LlmConfig, LlmProviderConfig,
    MemoryInferenceConfig, Modalities, Modality, ModelInfo, ModelLimit, ModelStatus,
    PartialCapabilities, PartialModalities, PartialModelInfo, PartialModelLimit, ProviderId,
    RouteConfig, SecretString, StopReason, TaskType, ToolCall, REQUIRED_TASK_TYPES,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_routes_use_dream_and_lawyer_names_only() {
        assert_eq!(
            serde_json::to_value(TaskType::MemoryDream).unwrap(),
            "memory_dream"
        );
        assert_eq!(
            serde_json::to_value(TaskType::MemoryLawyer).unwrap(),
            "memory_lawyer"
        );
        assert!(serde_json::from_str::<TaskType>("\"memory_judge\"").is_err());
        assert!(serde_json::from_str::<TaskType>("\"memory_extract\"").is_err());
    }
}
