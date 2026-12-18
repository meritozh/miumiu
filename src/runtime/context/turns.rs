//! Conversation turn lifecycle in mmdb: which kind of turn a run opens, and the
//! one place a turn's final status is written. The close record is the only
//! home of a turn's final status; readers take it from there.
use super::*;
use crate::agent::types::TokenUsage;
use crate::runtime::conversation::ConversationStatus;
use crate::runtime::run::{RunKind, RunRecord, RunStatus};

const RESTART_INTERRUPTION: &str = "turn interrupted by process restart";

/// The kind of turn a run opens. Every opener, and `close_turn` for a run that
/// never opened one, use this mapping.
pub(crate) fn opening_kind(run: &RunContext) -> TurnKind {
    match run.kind {
        RunKind::Work => TurnKind::Work,
        RunKind::Subagent if run.work.is_some() => TurnKind::Delegated,
        RunKind::Chat if run.parent_run_id.is_none() => TurnKind::Chat,
        _ => TurnKind::Agent,
    }
}

/// A final conversation status as a turn outcome. The error is cut to what mmdb keeps.
pub(crate) fn turn_outcome(
    status: ConversationStatus,
    error: Option<&str>,
    usage: Option<&TokenUsage>,
    elapsed_ms: Option<u64>,
) -> anyhow::Result<TurnOutcome> {
    let status = match status {
        ConversationStatus::Completed => TurnStatus::Completed,
        ConversationStatus::Failed => TurnStatus::Failed,
        ConversationStatus::Cancelled => TurnStatus::Cancelled,
        ConversationStatus::Interrupted => TurnStatus::Interrupted,
        ConversationStatus::Running => anyhow::bail!("a running turn has no final status"),
    };
    Ok(TurnOutcome {
        status,
        error: error.map(|error| bounded_text(error, MAX_TURN_ERROR_BYTES).to_owned()),
        usage: usage.map(|usage| TurnUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        }),
        elapsed_ms,
    })
}

/// A turn outcome's status as a conversation status.
pub(crate) fn conversation_status(status: TurnStatus) -> ConversationStatus {
    match status {
        TurnStatus::Completed => ConversationStatus::Completed,
        TurnStatus::Failed => ConversationStatus::Failed,
        TurnStatus::Cancelled => ConversationStatus::Cancelled,
        TurnStatus::Interrupted => ConversationStatus::Interrupted,
    }
}

fn ended_status(status: RunStatus) -> Option<ConversationStatus> {
    match status {
        RunStatus::Running => None,
        RunStatus::Completed => Some(ConversationStatus::Completed),
        RunStatus::Failed => Some(ConversationStatus::Failed),
        RunStatus::Cancelled => Some(ConversationStatus::Cancelled),
        RunStatus::Interrupted => Some(ConversationStatus::Interrupted),
    }
}

impl ContextCoordinator {
    /// Records that the turn of `run` ended. The first close decides: a turn that
    /// has already closed stays as it is, whoever closes it again and with what.
    /// A run that never opened a turn in its session gets a standalone record of
    /// the outcome. `presentation` becomes the turn's final view when given.
    ///
    /// The close record is `{run}:close`, written under the provenance the turn
    /// was opened with, so every caller writes the same identity.
    pub(crate) async fn close_turn(
        &self,
        run: &RunContext,
        outcome: TurnOutcome,
        presentation: Option<&ConversationTurnRecord>,
    ) -> anyhow::Result<()> {
        let _guard = self.write.lock().await;
        let event_id = format!("{}:close", run.run_id);
        let operation = operation_id(&event_id);
        let payload = match presentation {
            Some(turn) => serde_json::json!({ "presentation": turn }),
            None => Value::Null,
        };
        let bytes = serde_json::to_vec(&payload)?;
        let session = run.session_id.clone();
        let run_id = run.run_id.clone();
        let topic_id = run.topic_id.map(|id| id.to_string());
        let unopened = (opening_kind(run), run.parent_run_id.clone(), run.profile_id.clone());
        let database = self.database.clone();
        self.blocking
            .run(move || -> anyhow::Result<()> {
                let reader = database.context(ContextAccess::new(OWNER, Actor::System))?;
                if reader.operation_receipt(operation)?.is_some() {
                    return Ok(());
                }
                let (turn, parent_run, agent) = match reader.turn(&session, &run_id)? {
                    Some(TurnState::Closed(_)) => return Ok(()),
                    Some(TurnState::Open(open)) => {
                        (TurnMark::Close { outcome }, open.parent_run, open.agent)
                    }
                    None => {
                        let (kind, parent_run, agent) = unopened;
                        (TurnMark::Once { kind, outcome }, parent_run, Some(agent))
                    }
                };
                let mut access = ContextAccess::new(OWNER, Actor::System);
                access.agent = agent.filter(|agent| !agent.is_empty());
                access.session = Some(session.clone());
                access.run = Some(run_id);
                access.parent_run = parent_run;
                let input = HistoryInput {
                    sources: Vec::new(),
                    session,
                    topic_id,
                    event_id,
                    scope: Scope::Personal,
                    kind: HistoryKind::Notice,
                    turn,
                    media_type: "application/json".into(),
                    occurred_at_ms: chrono::Utc::now().timestamp_millis(),
                    expected_sequence: None,
                };
                database
                    .context(access)?
                    .append_history(operation, input, bytes.as_slice())?;
                Ok(())
            })
            .await?
    }

    /// Closes the turn of a run that has ended, with the status of its durable
    /// run record; a run without one (a graph agent node, a direct tool call)
    /// ended by interruption. A run still marked running, or whose harness
    /// outcome is not yet projected, keeps its turn open. Returns whether it closed.
    pub(crate) async fn close_ended_turn(&self, session: &str, run_id: &str) -> anyhow::Result<bool> {
        if crate::harness::ledger::AttemptLedger::preserve_run(&self.state, run_id)? {
            return Ok(false);
        }
        let record: Option<RunRecord> = self.runtime.get_state("runtime.runs", run_id.as_bytes())?;
        let (mut run, status, error) = match &record {
            Some(record) => match ended_status(record.status) {
                Some(status) => (record.context(), status, record.error.clone()),
                None => return Ok(false),
            },
            None => (
                RunContext::external(session, run_id, &crate::features::FeatureSnapshot::default()),
                ConversationStatus::Interrupted,
                Some(RESTART_INTERRUPTION.to_owned()),
            ),
        };
        // A turn is the run's turn in this session.
        run.session_id = session.to_owned();
        let elapsed_ms = record
            .as_ref()
            .and_then(|r| r.completed_at_ts.map(|end| end.saturating_sub(r.started_at_ts)));
        // Its records already present the turn; the close adds only the outcome.
        self.close_turn(&run, turn_outcome(status, error.as_deref(), None, elapsed_ms)?, None)
            .await?;
        Ok(true)
    }

    /// Startup: after interrupted messages and tool calls are settled, closes
    /// every open turn whose run has ended. Returns how many closed.
    pub(super) async fn close_ended_turns(&self) -> anyhow::Result<usize> {
        let mut closed = 0;
        let mut after: Option<TurnCursor> = None;
        loop {
            let cursor = after.clone();
            let page = self
                .call(self.access(None, Actor::System), move |store| {
                    store.open_turns(None, cursor.as_ref(), 100)
                })
                .await?;
            for turn in page.turns {
                if self.close_ended_turn(&turn.session, &turn.run).await? {
                    closed += 1;
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(closed),
            }
        }
    }

    pub(crate) async fn turn_state(&self, session: &str, run: &str) -> anyhow::Result<Option<TurnState>> {
        let (session, run) = (session.to_owned(), run.to_owned());
        self.call(self.access(None, Actor::System), move |store| store.turn(&session, &run))
            .await
    }
}
