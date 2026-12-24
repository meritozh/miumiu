//! A tool a client invokes directly, outside any model turn. Each operation is
//! a turn of its own in its session, under the operation's id as its run: the
//! call opens the turn and the result closes it. History is the operation's
//! only record, so a retry of the operation reads what happened from there.
use super::*;
use crate::agent::types::AgentEvent;
use crate::runtime::conversation::ConversationStatus;
use crate::tools::types::{ToolEffectContract, ToolResult};

const INTERRUPTED: &str = "tool operation ended before its result was recorded";
const RESULT_UNAVAILABLE: &str = "the recorded result of this tool operation is no longer available";

fn call_event(operation: &str) -> String {
    format!("daemon:tool:{operation}:call")
}

fn result_event(operation: &str) -> String {
    format!("daemon:tool:{operation}:result")
}

/// What history holds for a direct tool operation.
pub(crate) enum DirectToolRecord {
    /// No call was recorded, so the tool never ran for this operation.
    NotStarted,
    /// The operation ended; its result as recorded.
    Ended(ToolResult),
    /// The operation id names another run in the session: one of another
    /// kind, or a graph node's execution, whose turn is a tool's too but
    /// runs under its graph run.
    Taken,
}

impl ContextCoordinator {
    /// What history holds for operation `run`. An operation's turn is a
    /// tool's with no parent run; any other turn under its id is another
    /// run's. The caller holds the session's operation lock, so an operation
    /// whose turn is still open has no live owner: whoever opened it lost its
    /// result to a crash or a failed write. That turn ends now as interrupted,
    /// which records the call's effect as unknown, and the operation reads as
    /// ended with that result.
    pub(crate) async fn direct_tool_record(&self, run: &RunContext) -> anyhow::Result<DirectToolRecord> {
        match self.turn_state(&run.session_id, &run.run_id).await? {
            None => return Ok(DirectToolRecord::NotStarted),
            Some(TurnState::Open(open)) if open.kind == TurnKind::Tool && open.parent_run.is_none() => {
                let outcome = turn_outcome(ConversationStatus::Interrupted, Some(INTERRUPTED), None, None)?;
                self.close_turn(run, outcome, None).await?;
            }
            Some(TurnState::Closed(closed)) if closed.kind == TurnKind::Tool && closed.parent_run.is_none() => {}
            Some(_) => return Ok(DirectToolRecord::Taken),
        }
        Ok(DirectToolRecord::Ended(self.recorded_result(run).await?))
    }

    /// Opens the operation's turn with its call. Nothing may run the tool
    /// before this returns: a call in history is what a retry treats as dispatched.
    pub(crate) async fn begin_direct_tool(
        &self,
        run: &RunContext,
        tool_name: &str,
        input: &Value,
        effect_contract: ToolEffectContract,
    ) -> anyhow::Result<()> {
        let call = AgentEvent::ToolStart {
            tool_name: tool_name.to_owned(),
            tool_call_id: run.run_id.clone(),
            arguments: input.clone(),
            effect_contract,
        };
        self.append_marked(
            run,
            TurnMark::Open { kind: TurnKind::Tool },
            call_event(&run.run_id),
            HistoryKind::ToolCall { message_id: None, call_id: run.run_id.clone(), tool_name: tool_name.to_owned() },
            serde_json::to_value(call)?,
            Vec::new(),
        )
        .await?;
        Ok(())
    }

    /// Closes the operation's turn with its result, which a retry returns as is.
    pub(crate) async fn end_direct_tool(
        &self,
        run: &RunContext,
        tool_name: &str,
        result: &ToolResult,
    ) -> anyhow::Result<()> {
        let status = if result.success { ConversationStatus::Completed } else { ConversationStatus::Failed };
        let end = AgentEvent::ToolEnd {
            tool_name: tool_name.to_owned(),
            tool_call_id: run.run_id.clone(),
            result: serde_json::to_string(result)?,
            success: result.success,
            outcome: result.outcome,
            error: result.error.clone(),
        };
        self.append_marked(
            run,
            TurnMark::Close { outcome: turn_outcome(status, result.error.as_deref(), None, None)? },
            result_event(&run.run_id),
            HistoryKind::ToolResult { call_id: run.run_id.clone(), outcome: recovery::history_outcome(result.outcome) },
            serde_json::to_value(end)?,
            result.context_sources.clone(),
        )
        .await?;
        Ok(())
    }

    /// The result an ended operation recorded. The operation's own close holds
    /// the whole `ToolResult`; a close that ended it from outside (a restart,
    /// or a retry that found the turn open) settled the call as unknown.
    async fn recorded_result(&self, run: &RunContext) -> anyhow::Result<ToolResult> {
        let (session, call_id) = (run.session_id.clone(), run.run_id.clone());
        let (_, header) = self
            .call(self.access(None, Actor::System), move |store| store.tool_history(&session, &call_id))
            .await?;
        let header = header.ok_or_else(|| anyhow::anyhow!("a closed tool operation has no result"))?;
        let Some(HistoryEntry { kind: HistoryKind::ToolResult { outcome, .. }, event_id, .. }) = &header.history else {
            anyhow::bail!("a tool operation's result index references a different event kind");
        };
        let outcome = recovery::runtime_outcome(*outcome);
        let without_output = |error: &str| ToolResult {
            context_sources: Vec::new(),
            success: outcome.is_success(),
            output: Value::Null,
            outcome,
            error: Some(error.to_owned()),
        };
        if *event_id != result_event(&run.run_id) {
            return Ok(without_output(turns::UNPAIRED_CALL));
        }
        let bytes = match self.read_whole(&header.pin).await {
            Ok(bytes) => bytes,
            Err(error) if recovery::unavailable(&error) => return Ok(without_output(RESULT_UNAVAILABLE)),
            Err(error) => return Err(error),
        };
        let AgentEvent::ToolEnd { result, .. } = serde_json::from_slice(&bytes)? else {
            anyhow::bail!("a tool operation's result is not a tool end event");
        };
        Ok(serde_json::from_str(&result)?)
    }
}
