//! A node execution of a graph no Work owns, outside any model turn. Each
//! execution is a turn of its own in its graph's session, under the
//! execution's id as its run (and as its call's id), the shape of a direct
//! tool operation's: the node's call opens the turn, whatever the node
//! records meanwhile continues it, and its result closes it.
use super::*;
use crate::agent::types::AgentEvent;
use crate::runtime::conversation::ConversationStatus;
use crate::tools::types::{ToolEffectContract, ToolResult};

impl ContextCoordinator {
    /// Opens the turn of the node execution `run` with its call to
    /// `tool_name` on `input`; returns the call's record, which what the
    /// node does may depend on.
    pub(crate) async fn begin_node_turn(
        &self,
        run: &RunContext,
        tool_name: &str,
        input: &Value,
        effect_contract: ToolEffectContract,
    ) -> anyhow::Result<RecordPin> {
        let call = AgentEvent::ToolStart {
            tool_call_id: run.run_id.clone(),
            tool_name: tool_name.to_owned(),
            arguments: input.clone(),
            effect_contract,
        };
        let receipt = self
            .append_marked(
                run,
                TurnMark::Open { kind: TurnKind::Tool },
                format!("{}:leaf:call", run.run_id),
                HistoryKind::ToolCall { message_id: None, call_id: run.run_id.clone(), tool_name: tool_name.to_owned() },
                serde_json::to_value(call)?,
                Vec::new(),
            )
            .await?;
        Ok(receipt.pin)
    }

    /// Closes the turn of the node execution `run` with its result: completed
    /// when the node succeeded, failed otherwise.
    pub(crate) async fn end_node_turn(&self, run: &RunContext, tool_name: &str, result: &ToolResult) -> anyhow::Result<()> {
        let status = if result.success { ConversationStatus::Completed } else { ConversationStatus::Failed };
        let end = AgentEvent::ToolEnd {
            tool_call_id: run.run_id.clone(),
            tool_name: tool_name.to_owned(),
            result: result.output.to_string(),
            success: result.success,
            outcome: result.outcome,
            error: result.error.clone(),
        };
        self.append_marked(
            run,
            TurnMark::Close { outcome: turn_outcome(status, result.error.as_deref(), None, None)? },
            format!("{}:leaf:result", run.run_id),
            HistoryKind::ToolResult { call_id: run.run_id.clone(), outcome: recovery::history_outcome(result.outcome) },
            serde_json::to_value(end)?,
            result.context_sources.clone(),
        )
        .await?;
        Ok(())
    }
}
