//! Conversation projection: persisted DTOs plus the stateful projector.
//!
//! The persisted DTOs, projector, and event stream were moved to
//! miumiu-storage-contracts (Phase 2c). Re-exported here so existing
//! `crate::runtime::conversation::*` paths keep working unchanged.

pub use miumiu_storage_contracts::conversation::{
    tool_summary, ConversationDisposition, ConversationEvent, ConversationItemContent,
    ConversationItemRecord, ConversationProjection, ConversationProjector, ConversationStatus,
    ConversationTurnRecord, NoticeLevel, ToolCategory, CONVERSATION_SCHEMA_VERSION,
};

pub use miumiu_contracts::llm::{AgentEvent, TokenUsage};
#[cfg(test)]
use miumiu_core::RunKind;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::StopReason;

    fn projector() -> ConversationProjector {
        ConversationProjector::new(ConversationTurnRecord::new(
            "session",
            "run",
            RunKind::Chat,
            "hello",
        ))
    }

    #[test]
    fn projection_ignores_duplicate_deltas() {
        let turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        let mut projection = ConversationProjection::new(turn);
        let item = ConversationItemRecord {
            source: None,
            item_id: "answer".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Running,
            started_at_ts: 1,
            completed_at_ts: None,
            content: ConversationItemContent::AssistantMessage {
                text: String::new(),
            },
        };
        projection.apply(&ConversationEvent::ItemStarted {
            session_id: "session".into(),
            run_id: "run".into(),
            item,
        });
        let delta = ConversationEvent::ItemDelta {
            session_id: "session".into(),
            run_id: "run".into(),
            item_id: "answer".into(),
            revision: 2,
            delta: "hi".into(),
        };
        assert!(projection.apply(&delta));
        assert!(!projection.apply(&delta));
        assert_eq!(
            projection.turn().items[1].content,
            ConversationItemContent::AssistantMessage { text: "hi".into() }
        );
    }

    #[test]
    fn projector_preserves_tool_lineage_and_segments() {
        let mut projector = projector();
        projector.apply_agent_event(AgentEvent::Reasoning {
            delta: "think".into(),
        });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            arguments: serde_json::json!({"path": "src/lib.rs"}),
            effect_contract: crate::tools::types::ToolEffectContract::read_only(),
            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            result: serde_json::json!({"file_size_bytes": 42}).to_string(),
            success: true,
            outcome: crate::tools::types::ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::TextDelta {
            delta: "done".into(),
        });
        projector.apply_agent_event(AgentEvent::Done {
            stop_reason: StopReason::Stop,
            usage: TokenUsage::default(),
        });

        assert_eq!(projector.turn().status, ConversationStatus::Completed);
        assert!(projector.turn().items.iter().any(|item| {
            matches!(
                &item.content,
                ConversationItemContent::ToolCall {
                    tool_call_id,
                    summary,
                    ..
                } if tool_call_id == "call-1" && summary.contains("42 bytes")
            )
        }));
        assert!(projector.turn().items.iter().any(|item| {
            matches!(
                &item.content,
                ConversationItemContent::AssistantMessage { text } if text == "done"
            )
        }));
    }

    #[test]
    fn orphan_tool_end_becomes_a_visible_item() {
        let mut projector = projector();
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "mcp.weather".into(),
            tool_call_id: "orphan".into(),
            result: "{}".into(),
            success: false,
            outcome: crate::tools::types::ToolOutcome::FailedNoEffect,
            error: Some("offline".into()),
        });

        assert!(projector.turn().items.iter().any(|item| {
            item.item_id == "tool:orphan" && item.status == ConversationStatus::Failed
        }));
    }

    #[test]
    fn multiple_model_cycles_and_interleaved_tools_keep_stable_order() {
        let mut projector = projector();
        projector.apply_agent_event(AgentEvent::Reasoning {
            delta: "first thought".into(),
        });
        projector.apply_agent_event(AgentEvent::TextDelta {
            delta: "first answer".into(),
        });
        projector.apply_agent_event(AgentEvent::TurnStart { turn: 2 });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            arguments: serde_json::json!({"path":"one"}),
            effect_contract: crate::tools::types::ToolEffectContract::read_only(),
            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
        });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "grep".into(),
            tool_call_id: "call-2".into(),
            arguments: serde_json::json!({"pattern":"two"}),
            effect_contract: crate::tools::types::ToolEffectContract::read_only(),
            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "grep".into(),
            tool_call_id: "call-2".into(),
            result: serde_json::json!({"matches":[]}).to_string(),
            success: true,
            outcome: crate::tools::types::ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            result: serde_json::json!({"file_size_bytes":1}).to_string(),
            success: true,
            outcome: crate::tools::types::ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::TurnStart { turn: 3 });
        projector.apply_agent_event(AgentEvent::TextDelta {
            delta: "final answer".into(),
        });
        projector.apply_agent_event(AgentEvent::Done {
            stop_reason: StopReason::Stop,
            usage: TokenUsage::default(),
        });

        let turn = projector.turn();
        assert!(turn
            .items
            .windows(2)
            .all(|items| items[0].sequence < items[1].sequence));
        assert_eq!(
            turn.items
                .iter()
                .filter(|item| {
                    matches!(
                        item.content,
                        ConversationItemContent::AssistantMessage { .. }
                    )
                })
                .count(),
            2
        );
        assert!(["tool:call-1", "tool:call-2"].iter().all(|id| {
            turn.items
                .iter()
                .any(|item| item.item_id == *id && item.status == ConversationStatus::Completed)
        }));
    }

    #[test]
    fn failure_and_interrupt_finalize_active_items() {
        let mut failed = projector();
        failed.apply_agent_event(AgentEvent::Reasoning {
            delta: "thinking".into(),
        });
        failed.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "shell".into(),
            tool_call_id: "call".into(),
            arguments: serde_json::json!({"command":"false"}),
            effect_contract: crate::tools::types::ToolEffectContract::non_idempotent_write(),
            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
        });
        failed.apply_agent_event(AgentEvent::Error {
            message: "provider failed".into(),
        });
        assert_eq!(failed.turn().status, ConversationStatus::Failed);
        assert!(failed
            .turn()
            .items
            .iter()
            .all(|item| { item.sequence == 0 || item.status != ConversationStatus::Running }));

        let mut interrupted = projector();
        interrupted.apply_agent_event(AgentEvent::TextDelta {
            delta: "partial".into(),
        });
        let events = interrupted.interrupt("cancelled");
        assert!(matches!(
            events.last(),
            Some(ConversationEvent::TurnCompleted {
                status: ConversationStatus::Interrupted,
                ..
            })
        ));
        assert_eq!(
            interrupted.turn().items[1].status,
            ConversationStatus::Interrupted
        );
    }

    #[test]
    fn duplicate_boundary_events_are_idempotent() {
        let turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        let mut projection = ConversationProjection::new(turn.clone());
        let start = ConversationEvent::TurnStarted {
            session_id: "session".into(),
            run_id: "run".into(),
            turn,
        };
        assert!(!projection.apply(&start));

        let completed = ConversationEvent::TurnCompleted {
            session_id: "session".into(),
            run_id: "run".into(),
            status: ConversationStatus::Completed,
            completed_at_ts: 2,
            error: None,
            usage: None,
        };
        assert!(projection.apply(&completed));
        assert!(!projection.apply(&completed));
    }

    #[test]
    fn cancelled_is_a_first_class_terminal_conversation_status() {
        assert_eq!(
            serde_json::to_value(ConversationStatus::Cancelled).unwrap(),
            serde_json::json!("cancelled")
        );
    }
}
