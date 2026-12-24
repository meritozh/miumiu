//! A tool a client invokes directly, outside any model turn. Each operation is
//! a turn of its own in its session, under the operation's id as its run: the
//! call opens the turn and the result closes it (`DirectToolTurn`). History is
//! the operation's only record, so a retry of the operation reads what
//! happened from there.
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

/// A direct tool operation's turn, open from its call to its result
/// (`ContextCoordinator::begin_direct_tool`). One that ends without its
/// result recorded (its request was dropped mid-tool, or the result's write
/// failed) closes as interrupted once dropped, which settles its call's
/// effect as unknown, as a retry of the operation would; should that close
/// fail too, the turn stays open for a retry or the startup sweep to end.
pub(crate) struct DirectToolTurn {
    context: Arc<ContextCoordinator>,
    run: RunContext,
    tool_name: String,
    open: bool,
}

impl DirectToolTurn {
    /// Closes the turn with the operation's result, which a retry returns as is.
    pub(crate) async fn end(mut self, result: &ToolResult) -> anyhow::Result<()> {
        let status = if result.success { ConversationStatus::Completed } else { ConversationStatus::Failed };
        let end = AgentEvent::ToolEnd {
            tool_name: self.tool_name.clone(),
            tool_call_id: self.run.run_id.clone(),
            result: serde_json::to_string(result)?,
            success: result.success,
            outcome: result.outcome,
            error: result.error.clone(),
        };
        self.context
            .append_marked(
                &self.run,
                TurnMark::Close { outcome: turn_outcome(status, result.error.as_deref(), None, None)? },
                result_event(&self.run.run_id),
                HistoryKind::ToolResult { call_id: self.run.run_id.clone(), outcome: recovery::history_outcome(result.outcome) },
                serde_json::to_value(end)?,
                result.context_sources.clone(),
            )
            .await?;
        self.open = false;
        Ok(())
    }

    /// Leaves the turn open, as a process that died before the result was
    /// recorded leaves it.
    #[cfg(test)]
    pub(crate) fn abandon(mut self) {
        self.open = false;
    }
}

impl Drop for DirectToolTurn {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let (context, run) = (self.context.clone(), self.run.clone());
        handle.spawn(async move {
            if let Err(error) = context.interrupt_direct_tool(&run).await {
                tracing::warn!(run_id = %run.run_id, %error, "a direct tool call's turn stays open until a retry or the next start closes it");
            }
        });
    }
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
                self.interrupt_direct_tool(run).await?;
            }
            Some(TurnState::Closed(closed)) if closed.kind == TurnKind::Tool && closed.parent_run.is_none() => {}
            Some(_) => return Ok(DirectToolRecord::Taken),
        }
        Ok(DirectToolRecord::Ended(self.recorded_result(run).await?))
    }

    /// Opens the operation's turn with its call. Nothing may run the tool
    /// before this returns: a call in history is what a retry treats as dispatched.
    ///
    /// The open runs to its end on a task of its own, so the turn never opens
    /// without a `DirectToolTurn` to close it: the call's write, on a blocking
    /// thread, lands even when the request is dropped meanwhile, and the task
    /// then drops the turn nobody is left to take, which closes it.
    pub(crate) async fn begin_direct_tool(
        self: &Arc<Self>,
        run: &RunContext,
        tool_name: &str,
        input: &Value,
        effect_contract: ToolEffectContract,
    ) -> anyhow::Result<DirectToolTurn> {
        let call = AgentEvent::ToolStart {
            tool_name: tool_name.to_owned(),
            tool_call_id: run.run_id.clone(),
            arguments: input.clone(),
            effect_contract,
        };
        let payload = serde_json::to_value(call)?;
        let (context, run, tool_name) = (self.clone(), run.clone(), tool_name.to_owned());
        let opening = tokio::spawn(async move {
            context
                .append_marked(
                    &run,
                    TurnMark::Open { kind: TurnKind::Tool },
                    call_event(&run.run_id),
                    HistoryKind::ToolCall { message_id: None, call_id: run.run_id.clone(), tool_name: tool_name.clone() },
                    payload,
                    Vec::new(),
                )
                .await?;
            anyhow::Ok(DirectToolTurn { context, run, tool_name, open: true })
        });
        opening.await?
    }

    /// Ends the turn of operation `run`, which nobody will give its result
    /// any more, as interrupted: its call's effect is unknown. The turn ends
    /// outside the session's own calls (its request was dropped, or a retry
    /// found it open), so the session's watchers learn of it
    /// (`TurnCompleted`), and an input that waits in the session's queue for
    /// the session's open turn to end reads the session's turns again.
    async fn interrupt_direct_tool(&self, run: &RunContext) -> anyhow::Result<()> {
        let outcome = turn_outcome(ConversationStatus::Interrupted, Some(INTERRUPTED), None, None)?;
        self.close_turn(run, outcome, None).await?;
        self.announce_turn_end(
            &run.session_id,
            &run.run_id,
            ConversationStatus::Interrupted,
            chrono::Utc::now().timestamp_millis().max(0) as u64,
            Some(INTERRUPTED.to_owned()),
        );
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
