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

/// How a call reads once its turn ended without its result.
pub(super) const UNPAIRED_CALL: &str =
    "the turn ended before this call recorded its result; reconcile the existing effect before retrying";

/// One tool call of a turn: who was called, and how it ended once it has a result.
#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallReceipt {
    pub id: String,
    pub name: String,
    /// `None` while the call has no result.
    pub outcome: Option<crate::tools::types::ToolOutcome>,
}

/// The tool calls recorded in the turn of `run` in `session`, in call identity
/// order, read from the turn's call index alone.
#[cfg(feature = "feature-work")]
pub(crate) fn turn_receipts(store: &ContextStore<'_>, session: &str, run: &str) -> anyhow::Result<Vec<CallReceipt>> {
    turn_calls(store, session, run)?
        .into_iter()
        .map(|call| {
            let Some(HistoryEntry { kind: HistoryKind::ToolCall { tool_name, .. }, .. }) = call.call.history else {
                anyhow::bail!("a turn's call index references a record that is not a tool call");
            };
            let outcome = match call.result.and_then(|result| result.history) {
                None => None,
                Some(HistoryEntry { kind: HistoryKind::ToolResult { outcome, .. }, .. }) => {
                    Some(super::recovery::runtime_outcome(outcome))
                }
                Some(_) => anyhow::bail!("a call's result index references a record that is not a tool result"),
            };
            Ok(CallReceipt { id: call.call_id, name: tool_name, outcome })
        })
        .collect()
}

/// The arguments the call `call_id` of the turn of `run` in `session` was
/// made with, as the turn records the call's start; none when the turn
/// records no such call, or its record cannot be read whole: it or a source
/// of it was withdrawn, its session's content is gone, or its sources are
/// past what a read may check.
#[cfg(feature = "feature-work")]
pub(crate) fn turn_call_arguments(store: &ContextStore<'_>, session: &str, run: &str, call_id: &str) -> anyhow::Result<Option<Value>> {
    let Some(call) = turn_calls(store, session, run)?.into_iter().find(|call| call.call_id == call_id) else {
        return Ok(None);
    };
    let page = match store.read_payload(&call.call.pin, 0, mmdb::context::MAX_RECORD_BYTES) {
        Ok(page) => page,
        Err(ContextError::Unavailable(_) | ContextError::Expired(_) | ContextError::BudgetExceeded) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if page.next_offset.is_some() {
        return Ok(None);
    }
    Ok(match serde_json::from_slice(&page.bytes) {
        Ok(crate::agent::types::AgentEvent::ToolStart { arguments, .. }) => Some(arguments),
        _ => None,
    })
}

fn turn_calls(store: &ContextStore<'_>, session: &str, run: &str) -> ContextResult<Vec<TurnCall>> {
    let mut calls = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = store.turn_calls(session, run, after.as_deref(), 100)?;
        calls.extend(page.calls);
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(calls),
        }
    }
}

/// Gives each call of the run's open turn that has no result an `EffectUnknown`
/// result, written under the call's own provenance so it continues the same
/// turn. A call whose original is unavailable, or at the dependency depth
/// limit, gets a content-free result that pairs with it by identity alone.
fn settle_unpaired_calls(database: &Database, session: &str, run: &str) -> anyhow::Result<()> {
    let reader = database.context(ContextAccess::new(OWNER, Actor::System))?;
    for call in turn_calls(&reader, session, run)?.into_iter().filter(|call| call.result.is_none()) {
        settle_call(database, &call.call)?;
    }
    Ok(())
}

fn settle_call(database: &Database, call: &RecordHeader) -> anyhow::Result<()> {
    let unknown = crate::tools::types::ToolOutcome::EffectUnknown;
    write_call_result(database, call, unknown, String::new(), Some(UNPAIRED_CALL.into()))
}

/// Writes the result of `call`: `outcome`, with `result` and `error` in its
/// `ToolEnd`, as live dispatch writes one, under the call's own provenance
/// so it continues the same turn. A call whose original is unavailable, or
/// at the dependency depth limit, gets a content-free result that pairs
/// with it by identity alone.
fn write_call_result(
    database: &Database,
    call: &RecordHeader,
    outcome: crate::tools::types::ToolOutcome,
    result: String,
    error: Option<String>,
) -> anyhow::Result<()> {
    let Some(HistoryEntry {
        kind: HistoryKind::ToolCall { call_id, tool_name, .. },
        session,
        topic_id,
        ..
    }) = &call.history
    else {
        anyhow::bail!("a turn's call index references a record that is not a tool call");
    };
    let writer = call.provenance.run.clone().unwrap_or_default();
    let mut access = ContextAccess::new(OWNER, Actor::System);
    access.agent = call.provenance.agent.clone();
    access.session = Some(session.clone());
    access.run = call.provenance.run.clone();
    access.parent_run = call.provenance.parent_run.clone();
    let store = database.context(access)?;
    let event_id = format!("{writer}:tool:{call_id}:result");
    let record = |event_id: &str| HistoryInput {
        sources: Vec::new(),
        session: session.clone(),
        topic_id: topic_id.clone(),
        event_id: event_id.to_owned(),
        scope: call.scope.clone(),
        kind: HistoryKind::ToolResult { call_id: call_id.clone(), outcome: super::recovery::history_outcome(outcome) },
        turn: TurnMark::Continue,
        media_type: "application/json".into(),
        occurred_at_ms: chrono::Utc::now().timestamp_millis(),
        expected_sequence: None,
    };
    let ended = serde_json::to_vec(&crate::agent::types::AgentEvent::ToolEnd {
        tool_name: tool_name.clone(),
        tool_call_id: call_id.clone(),
        result,
        success: outcome == crate::tools::types::ToolOutcome::Succeeded,
        outcome,
        error,
    })?;
    match store.append_history(operation_id(&event_id), record(&event_id), ended.as_slice()) {
        Ok(_) => {}
        Err(ContextError::Unavailable(_) | ContextError::BudgetExceeded) => {
            let event_id = format!("{event_id}:unknown");
            store.append_history(operation_id(&event_id), record(&event_id), std::io::empty())?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

impl ContextCoordinator {
    /// Records that the turn of `run` ended. The first close decides: a turn that
    /// has already closed stays as it is, whoever closes it again and with what.
    /// A run that never opened a turn in its session gets a standalone record of
    /// the outcome. `presentation` becomes the turn's final view when given.
    ///
    /// A turn that ends takes no more records, so each of its calls still
    /// without a result gets an `EffectUnknown` one first: a closed turn has
    /// every call settled, whoever closed it.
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
        let (session, run_id) = (run.session_id.clone(), run.run_id.clone());
        // `None` once this close is already recorded.
        let prior = self
            .call(self.access(None, Actor::System), move |store| {
                if store.operation_receipt(operation)?.is_some() {
                    return Ok(None);
                }
                Ok(Some(store.turn(&session, &run_id)?))
            })
            .await?;
        let Some(prior) = prior else { return Ok(()) };
        let (turn, parent_run, agent) = match prior {
            Some(TurnState::Closed(_)) => return Ok(()),
            Some(TurnState::Open(open)) => {
                self.settle_unpaired(&run.session_id, &run.run_id).await?;
                (TurnMark::Close { outcome }, open.parent_run, open.agent)
            }
            None => (
                TurnMark::Once { kind: opening_kind(run), outcome },
                run.parent_run_id.clone(),
                Some(run.profile_id.clone()),
            ),
        };
        let payload = match presentation {
            Some(turn) => serde_json::json!({ "presentation": turn }),
            None => Value::Null,
        };
        let bytes = serde_json::to_vec(&payload)?;
        let mut access = ContextAccess::new(OWNER, Actor::System);
        access.agent = agent.filter(|agent| !agent.is_empty());
        access.session = Some(run.session_id.clone());
        access.run = Some(run.run_id.clone());
        access.parent_run = parent_run;
        let input = HistoryInput {
            sources: Vec::new(),
            session: run.session_id.clone(),
            topic_id: run.topic_id.map(|id| id.to_string()),
            event_id,
            scope: Scope::Personal,
            kind: HistoryKind::Notice,
            turn,
            media_type: "application/json".into(),
            occurred_at_ms: chrono::Utc::now().timestamp_millis(),
            expected_sequence: None,
        };
        self.call(access, move |store| store.append_history(operation, input, bytes.as_slice()))
            .await?;
        Ok(())
    }

    /// Gives the call `call_id` of the open turn of `run` in `session` the
    /// result its caller learned after the fact (`write_call_result`): one
    /// a call already has stays. Errs when the turn records no such call.
    pub(crate) async fn record_call_result(
        &self,
        session: &str,
        run: &str,
        call_id: &str,
        outcome: crate::tools::types::ToolOutcome,
        result: String,
        error: Option<String>,
    ) -> anyhow::Result<()> {
        let _guard = self.write.lock().await;
        let (session, run, call_id) = (session.to_owned(), run.to_owned(), call_id.to_owned());
        let database = self.database.clone();
        self.blocking
            .run(move || -> anyhow::Result<()> {
                let reader = database.context(ContextAccess::new(OWNER, Actor::System))?;
                let call = turn_calls(&reader, &session, &run)?
                    .into_iter()
                    .find(|call| call.call_id == call_id)
                    .ok_or_else(|| anyhow::anyhow!("the turn of run '{run}' records no call '{call_id}'"))?;
                if call.result.is_some() {
                    return Ok(());
                }
                write_call_result(&database, &call.call, outcome, result, error)
            })
            .await?
    }

    /// Settles the unpaired calls of an open turn before its close is written:
    /// a crash in between leaves the turn open for startup recovery to finish.
    async fn settle_unpaired(&self, session: &str, run: &str) -> anyhow::Result<()> {
        let (session, run) = (session.to_owned(), run.to_owned());
        let database = self.database.clone();
        self.blocking
            .run(move || settle_unpaired_calls(&database, &session, &run))
            .await?
    }

    /// Closes the turn of a run that has ended, with the status of its durable
    /// run record; a run without one (a graph node's execution, a direct tool call)
    /// ended by interruption. A run still marked running, or whose harness
    /// outcome is not yet projected, keeps its turn open. The session's
    /// watchers learn that the turn ended (`TurnCompleted`): it ends outside
    /// any live call of theirs, after a reconciliation, a recovery or a
    /// retried projection. Returns whether it closed the turn now.
    pub(crate) async fn close_ended_turn(&self, session: &str, run_id: &str) -> anyhow::Result<bool> {
        if crate::harness::ledger::AttemptLedger::preserve_run(&self.state, run_id)?
            || matches!(self.turn_state(session, run_id).await?, Some(TurnState::Closed(_)))
        {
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
        #[cfg(test)]
        anyhow::ensure!(!self.take_failing_close(), "the turn's close could not be written");
        // Its records already present the turn; the close adds only the outcome.
        self.close_turn(&run, turn_outcome(status, error.as_deref(), None, elapsed_ms)?, None)
            .await?;
        let completed_at_ts = record
            .as_ref()
            .and_then(|r| r.completed_at_ts)
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis().max(0) as u64);
        self.announce_turn_end(session, run_id, status, completed_at_ts, error);
        Ok(true)
    }

    /// Has the next `closes` closes of an ended run's turn fail, as a store
    /// that cannot write them would (`close_ended_turn`).
    #[cfg(test)]
    pub(crate) fn fail_next_closes(&self, closes: usize) {
        self.failing_closes.store(closes, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether this close of an ended run's turn is to fail
    /// (`fail_next_closes`).
    #[cfg(test)]
    fn take_failing_close(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.failing_closes.try_update(SeqCst, SeqCst, |closes| closes.checked_sub(1)).is_ok()
    }

    /// Tells the session's watchers that the turn of `run_id` ended outside
    /// any live call of theirs (`TurnCompleted` among the presentations): the
    /// session's stream forwards it, and an input waiting in the session's
    /// queue for its open turn to end reads the session's turns again.
    pub(super) fn announce_turn_end(
        &self,
        session: &str,
        run_id: &str,
        status: ConversationStatus,
        completed_at_ts: u64,
        error: Option<String>,
    ) {
        let _ = self.presentations.send(ConversationEvent::TurnCompleted {
            session_id: session.to_owned(),
            run_id: run_id.to_owned(),
            status,
            completed_at_ts,
            error,
            usage: None,
        });
    }

    /// How a turn the previous process left open ends, by what the ledger
    /// decided about its run (`attempt`), or `None` while it has a live owner.
    ///
    /// After a restart nothing runs in memory, so a live owner is a harness
    /// attempt: one whose outcome is still undecided (it awaits reconciliation
    /// or a handoff, and whoever decides it projects the outcome and closes
    /// the turn), or a decided one whose outcome the startup replay could not
    /// project (the projection retry, handed it by the harness's `restore`,
    /// projects it and closes the turn). Every other open turn was cut off by
    /// the restart and ends now: with its attempt's decided outcome (a round's
    /// attempt whose projection its owner still has to take, too), else its
    /// run record's terminal status, else Interrupted (a run without a record:
    /// a graph node's execution, a direct tool call).
    pub(super) fn restart_end(
        &self,
        attempt: crate::harness::ledger::RunAttempt,
        open: &OpenTurn,
    ) -> anyhow::Result<Option<(RunContext, TurnOutcome)>> {
        use crate::harness::ledger::RunAttempt;
        let record: Option<RunRecord> = self.runtime.get_state("runtime.runs", open.run.as_bytes())?;
        let (status, error, ended_at) = match attempt {
            RunAttempt::Undecided | RunAttempt::Unprojected { .. } => return Ok(None),
            RunAttempt::Decided { status, error, ended_at_ts } => (status, error, Some(ended_at_ts)),
            RunAttempt::None => match &record {
                Some(r) if r.status != RunStatus::Running => (r.status, r.error.clone(), r.completed_at_ts),
                _ => (RunStatus::Interrupted, Some(RESTART_INTERRUPTION.to_owned()), None),
            },
        };
        let status = ended_status(status).unwrap_or(ConversationStatus::Interrupted);
        let elapsed_ms = record
            .as_ref()
            .zip(ended_at)
            .map(|(r, end)| end.saturating_sub(r.started_at_ts));
        let mut run = match &record {
            Some(record) => record.context(),
            None => RunContext::external(&open.session, &open.run, &crate::features::FeatureSnapshot::default()),
        };
        run.session_id = open.session.clone();
        Ok(Some((run, turn_outcome(status, error.as_deref(), None, elapsed_ms)?)))
    }

    pub(crate) async fn turn_state(&self, session: &str, run: &str) -> anyhow::Result<Option<TurnState>> {
        let (session, run) = (session.to_owned(), run.to_owned());
        self.call(self.access(None, Actor::System), move |store| store.turn(&session, &run))
            .await
    }
}
