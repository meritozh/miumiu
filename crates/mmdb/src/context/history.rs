use crate::{Actor, OperationId, TemporalFacts};
use super::sessions::{session_head_key, SessionHead};
use super::storage::*;
use super::*;
use std::io::{ErrorKind, Read};

fn history_message_id(kind: &HistoryKind) -> Option<&str> {
    match kind {
        HistoryKind::AssistantStarted { message_id }
        | HistoryKind::AssistantFragment { message_id, .. }
        | HistoryKind::AssistantTerminal { message_id, .. }
        | HistoryKind::ToolCall {
            message_id: Some(message_id),
            ..
        } => Some(message_id),
        _ => None,
    }
}

struct HistoryPosition {
    session_tail: Vec<u8>,
    next_sequence: u64,
    call_sources: Vec<RecordPin>,
    message_transition: Option<(Vec<u8>, MessageState)>,
    turn: TurnTransition,
}

/// What a new record does to the session's turns, decided before it commits.
enum TurnTransition {
    Continue { turn_run: String },
    Open(OpenTurn),
    Close(TurnSummary),
    Once { turn_run: Option<String> },
}

impl TurnTransition {
    fn turn_run(&self) -> Option<&str> {
        match self {
            Self::Continue { turn_run } => Some(turn_run),
            Self::Open(open) => Some(&open.run),
            Self::Close(summary) => Some(&summary.run),
            Self::Once { turn_run } => turn_run.as_deref(),
        }
    }
}

fn open_turn_key(owner: &str, session: &str, run: &str) -> Vec<u8> {
    identity_key(TAG_OPEN_TURN, owner, session, run)
}

pub(super) fn turn_key(owner: &str, session: &str, run: &str) -> Vec<u8> {
    identity_key(TAG_TURN, owner, session, run)
}

fn turn_call_key(owner: &str, session: &str, run: &str, call_id: &str) -> Vec<u8> {
    let mut key = identity_key(TAG_TURN_CALL, owner, session, run);
    segment(&mut key, call_id.as_bytes());
    key
}

/// Reads up to one chunk, returning how many bytes it holds (zero at the end).
fn fill_chunk<R: Read>(payload: &mut R, buffer: &mut [u8]) -> ContextResult<usize> {
    let mut used = 0;
    while used < buffer.len() {
        match payload.read(&mut buffer[used..]) {
            Ok(0) => break,
            Ok(count) => used += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(used)
}

fn validate_outcome(outcome: &TurnOutcome) -> ContextResult<()> {
    if outcome
        .error
        .as_ref()
        .is_some_and(|error| error.len() > MAX_TURN_ERROR_BYTES)
    {
        return Err(ContextError::InvalidInput(format!(
            "a turn error must have at most {MAX_TURN_ERROR_BYTES} bytes"
        )));
    }
    Ok(())
}

impl ContextStore<'_> {
    /// Enumerate native history without relying on an application projection;
    /// purged sessions are left out. This recovery catalog requires trusted
    /// harness authority.
    pub fn history_sessions(
        &self,
        limit: usize,
        after: Option<&str>,
    ) -> ContextResult<HistorySessionPage> {
        if !matches!(self.access.actor, Actor::System | Actor::Operator) {
            return Err(ContextError::AccessDenied);
        }
        if let Some(after) = after {
            validate_name(after, "session cursor")?;
        }
        let _guard = self.db.write_lock.lock();
        let prefix = meta_key(TAG_HISTORY_HEAD, &owner_key(&self.access.owner));
        let start = after.map_or_else(
            || prefix.clone(),
            |session| meta_key(TAG_HISTORY_HEAD, &session_key(&self.access.owner, session)),
        );
        let (sessions, next) = paginate_prefix(
            &self.parts.meta,
            &prefix,
            start,
            after.is_some(),
            limit,
            "session page limit must be 1..=100",
            |key, _| {
                let tail = &key[prefix.len()..];
                if tail.len() < 4 {
                    return Err(ContextError::Corrupt("invalid session index".into()));
                }
                let length = u32::from_be_bytes(
                    tail[..4]
                        .try_into()
                        .map_err(|_| ContextError::Corrupt("invalid session length".into()))?,
                ) as usize;
                if length != tail.len() - 4 {
                    return Err(ContextError::Corrupt("invalid session key length".into()));
                }
                String::from_utf8(tail[4..].to_vec())
                    .map_err(|_| ContextError::Corrupt("invalid session identity".into()))
            },
            |session, value| {
                let head: SessionHead = decode(value)?;
                let listed = self.check_scope(&head.scope).is_ok()
                    && !matches!(head.state, SessionState::Purged { .. });
                Ok(listed.then(|| session.clone()))
            },
        )?;
        Ok(HistorySessionPage { sessions, next })
    }

    /// Appends an exact payload using bounded buffers. No event becomes visible
    /// until its complete payload, history position and receipt are committed.
    pub fn append_history<R: Read>(
        &self,
        operation: OperationId,
        input: HistoryInput,
        mut payload: R,
    ) -> ContextResult<WriteReceipt> {
        self.validate_history_input(&input)?;
        let event_key = identity_key(TAG_EVENT, &self.access.owner, &input.session, &input.event_id);
        let pin = self.fresh_pin(RecordKind::History);
        // The first chunk shows whether the payload is empty, which decides how
        // a tool result pairs with its call.
        let mut buffer = vec![0; PAYLOAD_CHUNK_BYTES];
        let mut used = fill_chunk(&mut payload, &mut buffer)?;
        let empty = used == 0;
        let needs_upload = {
            let _guard = self.db.write_lock.lock();
            if self.stored_operation(operation)?.is_some()
                || self.parts.meta.contains_key(&event_key)?
            {
                false
            } else {
                self.prepare_history(&input, empty)?;
                true
            }
        };
        let mut hasher = blake3::Hasher::new_keyed(&self.db.digest_key);
        let mut length = 0_u64;
        let mut chunk = 0_u64;
        let mut chunks = self.db.durable_batch();
        while used > 0 {
            hasher.update(&buffer[..used]);
            length = length
                .checked_add(used as u64)
                .ok_or(ContextError::BudgetExceeded)?;
            if needs_upload {
                self.write_chunk(&mut chunks, &pin, chunk, &buffer[..used]);
                // Persist the first chunk promptly. Group the remaining chunks into at most 1 MiB.
                if chunk == 0 || chunks.len() == 32 {
                    std::mem::replace(&mut chunks, self.db.durable_batch()).commit()?;
                }
            }
            chunk += 1;
            used = fill_chunk(&mut payload, &mut buffer)?;
        }
        if !chunks.is_empty() {
            chunks.commit()?;
        }
        let payload_digest = *hasher.finalize().as_bytes();
        let _guard = self.db.write_lock.lock();
        let previous_event: Option<StoredReceipt> = self.get_meta(&event_key)?;
        let digest = self.digest("append-history", &(&input, length, payload_digest))?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        let mut event_input = input.clone();
        event_input.expected_sequence = None;
        let event_digest = self.digest("history-event", &(&event_input, length, payload_digest))?;
        if let Some(previous) = previous_event {
            if previous.digest != event_digest {
                return Err(ContextError::IdempotencyConflict);
            }
            self.header_locked(&previous.receipt.pin)?;
            return self.commit_operation(
                self.db.durable_batch(),
                operation,
                digest,
                previous.receipt,
            );
        }
        if !needs_upload {
            return Err(ContextError::Corrupt("history receipt disappeared".into()));
        }
        let HistoryPosition {
            session_tail,
            next_sequence,
            call_sources,
            message_transition,
            turn,
        } = match self.prepare_history(&input, empty) {
            Ok(position) => position,
            Err(error) => {
                // The session may have ended during the upload: no record will
                // ever reach these chunks, and no sweep would find them.
                let mut discard = self.db.durable_batch();
                self.delete_payloads(&mut discard, &pin.record)?;
                if !discard.is_empty() {
                    discard.commit()?;
                }
                return Err(error);
            }
        };
        let history = HistoryEntry {
            session: input.session.clone(),
            topic_id: input.topic_id.clone(),
            event_id: input.event_id,
            sequence: next_sequence,
            kind: input.kind.clone(),
            turn: input.turn.clone(),
            turn_run: turn.turn_run().map(str::to_owned),
            media_type: input.media_type,
        };
        let mut header = self.build_header(
            pin.clone(),
            input.scope.clone(),
            call_sources,
            InformationKind::Observation,
            TemporalFacts::observed_at(input.occurred_at_ms),
            length,
            payload_digest,
            Some(history),
            None,
        );
        header.provenance.session = Some(input.session.clone());
        let receipt = WriteReceipt {
            pin: pin.clone(),
            history_sequence: Some(next_sequence),
        };
        let mut batch = self.db.durable_batch();
        if let Some((key, state)) = message_transition {
            batch.insert(&self.parts.meta, key, encode(&state)?);
        }
        self.put_header(&mut batch, &header)?;
        let mut order_key = meta_key(TAG_HISTORY_ORDER, &session_tail);
        order_key.extend_from_slice(&next_sequence.to_be_bytes());
        batch.insert(&self.parts.meta, order_key, encode(&pin.record)?);
        batch.insert(
            &self.parts.meta,
            session_head_key(&self.access.owner, &input.session),
            encode(&SessionHead {
                sequence: next_sequence,
                scope: input.scope,
                state: SessionState::Active,
            })?,
        );
        batch.insert(
            &self.parts.meta,
            event_key,
            encode(&StoredReceipt {
                digest: event_digest,
                receipt: receipt.clone(),
            })?,
        );
        let owner = &self.access.owner;
        match &turn {
            TurnTransition::Open(open) => batch.insert(
                &self.parts.meta,
                open_turn_key(owner, &input.session, &open.run),
                encode(open)?,
            ),
            TurnTransition::Close(summary) => {
                batch.remove(
                    &self.parts.meta,
                    open_turn_key(owner, &input.session, &summary.run),
                );
                batch.insert(
                    &self.parts.meta,
                    turn_key(owner, &input.session, &summary.run),
                    encode(summary)?,
                );
            }
            TurnTransition::Continue { .. } | TurnTransition::Once { .. } => {}
        }
        if let (HistoryKind::ToolCall { call_id, .. }, Some(turn_run)) = (&input.kind, turn.turn_run()) {
            batch.insert(
                &self.parts.meta,
                turn_call_key(owner, &input.session, turn_run, call_id),
                encode(&pin.record)?,
            );
        }
        match input.kind {
            HistoryKind::ToolCall { call_id, .. } => batch.insert(
                &self.parts.meta,
                identity_key(TAG_CALL, &self.access.owner, &input.session, &call_id),
                encode(&pin.record)?,
            ),
            HistoryKind::ToolResult { call_id, .. } => batch.insert(
                &self.parts.meta,
                identity_key(TAG_RESULT, &self.access.owner, &input.session, &call_id),
                encode(&pin.record)?,
            ),
            _ => {}
        }
        self.commit_operation(batch, operation, digest, receipt)
    }

    fn prepare_history(&self, input: &HistoryInput, empty: bool) -> ContextResult<HistoryPosition> {
        let head = self.session_head_locked(&input.session)?;
        if let Some(head) = &head {
            if head.state != SessionState::Active {
                return Err(ContextError::SessionInactive {
                    session: input.session.clone(),
                    state: head.state,
                });
            }
            if head.scope != input.scope {
                return Err(ContextError::InvalidInput(
                    "a session's history scope cannot change".into(),
                ));
            }
        }
        let sequence = head.map_or(0, |head| head.sequence);
        if let Some(expected) = input.expected_sequence {
            if expected != sequence {
                return Err(ContextError::HistoryConflict {
                    expected,
                    actual: sequence,
                });
            }
        }
        let mut call_sources = self.validate_call_link(input, empty)?;
        call_sources.extend(input.sources.clone());
        self.validate_history_sources(&input.scope, &call_sources)?;
        let message_transition = self.message_transition(input)?;
        let next_sequence = sequence
            .checked_add(1)
            .ok_or(ContextError::BudgetExceeded)?;
        let turn = self.turn_transition(input, next_sequence)?;
        Ok(HistoryPosition {
            session_tail: session_key(&self.access.owner, &input.session),
            next_sequence,
            call_sources,
            message_transition,
            turn,
        })
    }

    /// Applies the turn rule to a new record. Exact retries of an already
    /// committed event never reach this check, so they replay after a close.
    fn turn_transition(&self, input: &HistoryInput, sequence: u64) -> ContextResult<TurnTransition> {
        let owner = &self.access.owner;
        let session = input.session.as_str();
        let open = |run: &str| self.get_meta::<OpenTurn>(&open_turn_key(owner, session, run));
        let Some(run) = self.access.run.clone() else {
            // validate_history_input admits only `Once` without a run.
            return Ok(TurnTransition::Once { turn_run: None });
        };
        match &input.turn {
            TurnMark::Continue => {
                if open(&run)?.is_some() {
                    return Ok(TurnTransition::Continue { turn_run: run });
                }
                match &self.access.parent_run {
                    Some(parent) if open(parent)?.is_some() => Ok(TurnTransition::Continue {
                        turn_run: parent.clone(),
                    }),
                    _ => Err(ContextError::Turn(TurnViolation::NoOpenTurn)),
                }
            }
            TurnMark::Open { kind } => {
                if open(&run)?.is_some() {
                    return Err(ContextError::Turn(TurnViolation::AlreadyOpen));
                }
                if self.parts.meta.contains_key(turn_key(owner, session, &run))? {
                    return Err(ContextError::Turn(TurnViolation::AlreadyClosed));
                }
                if let Some(busy) = self.session_open_turn(session)? {
                    return Err(ContextError::Turn(TurnViolation::SessionBusy { open_run: busy.run }));
                }
                Ok(TurnTransition::Open(OpenTurn {
                    session: session.to_owned(),
                    run,
                    parent_run: self.access.parent_run.clone(),
                    agent: self.access.agent.clone(),
                    kind: *kind,
                    opened_sequence: sequence,
                }))
            }
            TurnMark::Close { outcome } => {
                let opened = open(&run)?.ok_or(ContextError::Turn(TurnViolation::NoOpenTurn))?;
                Ok(TurnTransition::Close(TurnSummary {
                    session: opened.session,
                    run: opened.run,
                    parent_run: opened.parent_run,
                    kind: opened.kind,
                    outcome: outcome.clone(),
                    opened_sequence: opened.opened_sequence,
                    closed_sequence: sequence,
                }))
            }
            TurnMark::Once { .. } => {
                if open(&run)?.is_some() {
                    return Err(ContextError::Turn(TurnViolation::AlreadyOpen));
                }
                Ok(TurnTransition::Once { turn_run: Some(run) })
            }
        }
    }

    /// The session's open turn, if any: a session holds at most one at a
    /// time. The caller holds the write lock.
    pub(super) fn session_open_turn(&self, session: &str) -> ContextResult<Option<OpenTurn>> {
        let prefix = meta_key(TAG_OPEN_TURN, &session_key(&self.access.owner, session));
        self.parts
            .meta
            .prefix(prefix)
            .next()
            .map(|entry| decode(&entry.value()?))
            .transpose()
    }

    /// The run's turn in this session: open, closed, or never opened (`None`).
    /// A `Once` record leaves no turn state.
    pub fn turn(&self, session: &str, run: &str) -> ContextResult<Option<TurnState>> {
        validate_name(session, "session")?;
        validate_name(run, "run")?;
        let _guard = self.db.write_lock.lock();
        self.session_head_locked(session)?;
        let owner = &self.access.owner;
        if let Some(open) = self.get_meta::<OpenTurn>(&open_turn_key(owner, session, run))? {
            return Ok(Some(TurnState::Open(open)));
        }
        Ok(self
            .get_meta::<TurnSummary>(&turn_key(owner, session, run))?
            .map(TurnState::Closed))
    }

    /// Open turns of one session, or of every session the handle's scopes can
    /// read. Listing across sessions is for trusted recovery only.
    pub fn open_turns(
        &self,
        session: Option<&str>,
        after: Option<&TurnCursor>,
        limit: usize,
    ) -> ContextResult<OpenTurnPage> {
        if session.is_none() && !matches!(self.access.actor, Actor::System | Actor::Operator) {
            return Err(ContextError::AccessDenied);
        }
        if let Some(session) = session {
            validate_name(session, "session")?;
        }
        if let Some(after) = after {
            validate_name(&after.session, "session cursor")?;
            validate_name(&after.run, "run cursor")?;
            if session.is_some_and(|session| session != after.session) {
                return Err(ContextError::InvalidInput(
                    "open turn cursor belongs to another session".into(),
                ));
            }
        }
        let _guard = self.db.write_lock.lock();
        let owner = &self.access.owner;
        let prefix = match session {
            Some(session) => {
                self.session_head_locked(session)?;
                meta_key(TAG_OPEN_TURN, &session_key(owner, session))
            }
            None => meta_key(TAG_OPEN_TURN, &owner_key(owner)),
        };
        let start = after.map_or_else(
            || prefix.clone(),
            |cursor| open_turn_key(owner, &cursor.session, &cursor.run),
        );
        let (turns, next) = paginate_prefix(
            &self.parts.meta,
            &prefix,
            start,
            after.is_some(),
            limit,
            "open turn page limit must be 1..=100",
            |_, value| {
                let open: OpenTurn = decode(value)?;
                Ok(TurnCursor {
                    session: open.session,
                    run: open.run,
                })
            },
            |_, value| {
                let open: OpenTurn = decode(value)?;
                match self.session_head_locked(&open.session) {
                    Ok(_) => Ok(Some(open)),
                    Err(ContextError::AccessDenied) => Ok(None),
                    Err(error) => Err(error),
                }
            },
        )?;
        Ok(OpenTurnPage { turns, next })
    }

    /// Tool calls recorded in one turn, in call identity order, with their results.
    pub fn turn_calls(
        &self,
        session: &str,
        run: &str,
        after: Option<&str>,
        limit: usize,
    ) -> ContextResult<TurnCallPage> {
        validate_name(session, "session")?;
        validate_name(run, "run")?;
        if let Some(after) = after {
            validate_name(after, "tool call cursor")?;
        }
        let _guard = self.db.write_lock.lock();
        self.session_head_locked(session)?;
        let owner = &self.access.owner;
        let prefix = identity_key(TAG_TURN_CALL, owner, session, run);
        let start = after.map_or_else(
            || prefix.clone(),
            |call_id| turn_call_key(owner, session, run, call_id),
        );
        let (calls, next) = paginate_prefix(
            &self.parts.meta,
            &prefix,
            start,
            after.is_some(),
            limit,
            "turn call page limit must be 1..=100",
            |key, _| {
                let tail = &key[prefix.len()..];
                let length = tail
                    .get(..4)
                    .and_then(|bytes| bytes.try_into().ok())
                    .map(u32::from_be_bytes)
                    .ok_or_else(|| ContextError::Corrupt("invalid turn call index".into()))?;
                if length as usize != tail.len() - 4 {
                    return Err(ContextError::Corrupt("invalid turn call key length".into()));
                }
                String::from_utf8(tail[4..].to_vec())
                    .map_err(|_| ContextError::Corrupt("invalid tool call identity".into()))
            },
            |call_id, value| {
                let call = self.head_locked(&decode(value)?)?;
                let result = self
                    .get_meta::<ContextRef>(&identity_key(TAG_RESULT, owner, session, call_id))?
                    .map(|result| self.head_locked(&result))
                    .transpose()?;
                Ok(Some(TurnCall {
                    call_id: call_id.clone(),
                    call,
                    result,
                }))
            },
        )?;
        Ok(TurnCallPage { calls, next })
    }

    fn validate_history_input(&self, input: &HistoryInput) -> ContextResult<()> {
        self.check_scope(&input.scope)?;
        validate_name(&input.session, "session")?;
        if let Some(topic_id) = &input.topic_id {
            validate_name(topic_id, "topic")?;
        }
        validate_name(&input.event_id, "event identity")?;
        validate_name(&input.media_type, "media type")?;
        match &input.turn {
            TurnMark::Once { outcome, .. } => validate_outcome(outcome)?,
            TurnMark::Close { outcome } => validate_outcome(outcome)?,
            TurnMark::Continue | TurnMark::Open { .. } => {}
        }
        if self.access.run.is_none() && !matches!(input.turn, TurnMark::Once { .. }) {
            return Err(ContextError::InvalidInput(
                "a record of a multi-record turn requires a run identity".into(),
            ));
        }
        if self
            .access
            .session
            .as_ref()
            .is_some_and(|session| session != &input.session)
            || (input.kind == HistoryKind::UserMessage
                && !matches!(
                    self.access.actor,
                    Actor::User | Actor::System | Actor::Operator
                ))
        {
            return Err(ContextError::AccessDenied);
        }
        match &input.kind {
            HistoryKind::AssistantStarted { message_id }
            | HistoryKind::AssistantFragment { message_id, .. }
            | HistoryKind::AssistantTerminal { message_id, .. } => {
                validate_name(message_id, "assistant message identity")?
            }
            HistoryKind::ToolCall {
                call_id,
                tool_name,
                message_id,
            } => {
                validate_name(call_id, "tool call identity")?;
                validate_name(tool_name, "tool name")?;
                if let Some(message_id) = message_id {
                    validate_name(message_id, "assistant message identity")?;
                }
            }
            HistoryKind::ToolResult { call_id, .. } => {
                validate_name(call_id, "tool call identity")?
            }
            _ => {}
        }
        Ok(())
    }

    fn message_transition(
        &self,
        input: &HistoryInput,
    ) -> ContextResult<Option<(Vec<u8>, MessageState)>> {
        let message_id = match &input.kind {
            HistoryKind::AssistantStarted { message_id }
            | HistoryKind::AssistantFragment { message_id, .. }
            | HistoryKind::AssistantTerminal { message_id, .. } => message_id,
            _ => return Ok(None),
        };
        let key = identity_key(TAG_MESSAGE, &self.access.owner, &input.session, message_id);
        let previous: Option<MessageState> = self.get_meta(&key)?;
        let state = match (&input.kind, previous) {
            (HistoryKind::AssistantStarted { .. }, None) => MessageState {
                next_fragment: 0,
                terminal: None,
                unavailable: false,
            },
            (HistoryKind::AssistantFragment { ordinal, .. }, Some(mut state))
                if state.terminal.is_none() && *ordinal == state.next_fragment =>
            {
                state.next_fragment = state
                    .next_fragment
                    .checked_add(1)
                    .ok_or(ContextError::BudgetExceeded)?;
                state
            }
            (HistoryKind::AssistantTerminal { status, .. }, Some(mut state))
                if state.terminal.is_none() =>
            {
                state.terminal = Some(*status);
                state
            }
            _ => {
                return Err(ContextError::InvalidInput(
                    "assistant stream identity, fragment order or terminal state conflict".into(),
                ))
            }
        };
        Ok(Some((key, state)))
    }

    pub fn message_state(
        &self,
        session: &str,
        message_id: &str,
    ) -> ContextResult<Option<MessageState>> {
        validate_name(session, "session")?;
        validate_name(message_id, "assistant message identity")?;
        let _guard = self.db.write_lock.lock();
        self.session_head_locked(session)?;
        self.get_meta(&identity_key(
            TAG_MESSAGE,
            &self.access.owner,
            session,
            message_id,
        ))
    }

    pub(crate) fn history_anchor_locked(
        &self,
        session: &str,
        sequence: u64,
    ) -> ContextResult<RecordHeader> {
        let mut key = meta_key(TAG_HISTORY_ORDER, &session_key(&self.access.owner, session));
        key.extend_from_slice(&sequence.to_be_bytes());
        let record: ContextRef = self.get_meta(&key)?.ok_or_else(|| {
            ContextError::InvalidInput("checkpoint history position has not been committed".into())
        })?;
        self.head_locked(&record)
    }

    pub(crate) fn message_available_locked(&self, history: &HistoryEntry) -> ContextResult<bool> {
        let Some(id) = history_message_id(&history.kind) else {
            return Ok(true);
        };
        let state: MessageState = self
            .get_meta(&identity_key(
                TAG_MESSAGE,
                &self.access.owner,
                &history.session,
                id,
            ))?
            .ok_or_else(|| ContextError::Corrupt("missing message lifecycle".into()))?;
        Ok(!state.unavailable)
    }

    pub(crate) fn invalidate_message(
        &self,
        batch: &mut fjall::OwnedWriteBatch,
        history: &HistoryEntry,
    ) -> ContextResult<()> {
        let Some(id) = history_message_id(&history.kind) else {
            return Ok(());
        };
        let key = identity_key(TAG_MESSAGE, &self.access.owner, &history.session, id);
        let mut state: MessageState = self
            .get_meta(&key)?
            .ok_or_else(|| ContextError::Corrupt("missing message lifecycle".into()))?;
        state.unavailable = true;
        batch.insert(&self.parts.meta, key, encode(&state)?);
        Ok(())
    }

    /// Checks a tool record against its pair and returns the availability
    /// dependency a result takes on its call. A result with an empty payload and
    /// an unknown outcome copies nothing from the call: it only records that the
    /// call's effect is unknown, so it pairs with the call by identity alone and
    /// can settle a call that is unavailable or at the dependency depth limit.
    fn validate_call_link(&self, input: &HistoryInput, empty: bool) -> ContextResult<Vec<RecordPin>> {
        match &input.kind {
            HistoryKind::ToolCall {
                call_id,
                message_id,
                ..
            } => {
                if let Some(message_id) = message_id {
                    let state: MessageState = self
                        .get_meta(&identity_key(
                            TAG_MESSAGE,
                            &self.access.owner,
                            &input.session,
                            message_id,
                        ))?
                        .ok_or_else(|| {
                            ContextError::InvalidInput(
                                "tool references an unknown assistant message".into(),
                            )
                        })?;
                    if state.unavailable {
                        return Err(ContextError::InvalidInput(
                            "tool references an unavailable assistant message".into(),
                        ));
                    }
                }
                if self.parts.meta.contains_key(identity_key(
                    TAG_CALL,
                    &self.access.owner,
                    &input.session,
                    call_id,
                ))? {
                    return Err(ContextError::IdempotencyConflict);
                }
            }
            HistoryKind::ToolResult { call_id, outcome } => {
                let reference: ContextRef = self
                    .get_meta(&identity_key(
                        TAG_CALL,
                        &self.access.owner,
                        &input.session,
                        call_id,
                    ))?
                    .ok_or_else(|| {
                        ContextError::InvalidInput(
                            "tool result has no preceding call in this session".into(),
                        )
                    })?;
                let paired = |tag| {
                    self.parts.meta.contains_key(identity_key(
                        tag,
                        &self.access.owner,
                        &input.session,
                        call_id,
                    ))
                };
                if empty && *outcome == ToolOutcome::EffectUnknown {
                    if paired(TAG_RESULT)? {
                        return Err(ContextError::IdempotencyConflict);
                    }
                    return Ok(Vec::new());
                }
                let header = self.head_locked(&reference)?;
                // Pair immutable originals using historical readability; purge
                // and message unavailability still invalidate the link.
                if !self.available_locked(&header.pin, false)? {
                    return Err(ContextError::Unavailable(reference));
                }
                if paired(TAG_RESULT)? {
                    return Err(ContextError::IdempotencyConflict);
                }
                return Ok(vec![header.pin]);
            }
            _ => {}
        }
        Ok(Vec::new())
    }

    /// The session's position: the sequence of its last record, zero for a
    /// session without history. Expiring or purging a session takes one more
    /// position, with no record at it, so views keyed on it see the change.
    pub fn history_position(&self, session: &str) -> ContextResult<u64> {
        validate_name(session, "session")?;
        let _guard = self.db.write_lock.lock();
        Ok(self
            .session_head_locked(session)?
            .map_or(0, |head| head.sequence))
    }

    /// Exact original headers for one call/result pair, including tombstones.
    /// Payload availability is still checked separately when reading bytes.
    pub fn tool_history(
        &self,
        session: &str,
        call_id: &str,
    ) -> ContextResult<(Option<RecordHeader>, Option<RecordHeader>)> {
        validate_name(session, "session")?;
        validate_name(call_id, "tool call identity")?;
        let _guard = self.db.write_lock.lock();
        let read_ref = |tag| -> ContextResult<Option<RecordHeader>> {
            self.get_meta::<ContextRef>(&identity_key(tag, &self.access.owner, session, call_id))?
                .map(|r| self.head_locked(&r))
                .transpose()
        };
        Ok((read_ref(TAG_CALL)?, read_ref(TAG_RESULT)?))
    }

    pub fn history(
        &self,
        session: &str,
        after_sequence: u64,
        limit: usize,
    ) -> ContextResult<HistoryPage> {
        validate_name(session, "session")?;
        if limit == 0 || limit > 100 {
            return Err(ContextError::InvalidInput(
                "history page limit must be 1..=100".into(),
            ));
        }
        let _guard = self.db.write_lock.lock();
        // A purged session's records are unavailable in every view, its listing too.
        if let state @ SessionState::Purged { .. } = self.session_state_locked(session)? {
            return Err(ContextError::SessionInactive { session: session.to_owned(), state });
        }
        let prefix = meta_key(TAG_HISTORY_ORDER, &session_key(&self.access.owner, session));
        let mut start = prefix.clone();
        start.extend_from_slice(&after_sequence.to_be_bytes());
        let mut entries = Vec::new();
        for entry in self.parts.meta.range(start.clone()..) {
            let (key, reference) = entry.into_inner()?;
            if !key.starts_with(&prefix) {
                break;
            }
            if key.as_ref() == start {
                continue;
            }
            if entries.len() == limit {
                let next_sequence = entries
                    .last()
                    .and_then(|header: &RecordHeader| header.history.as_ref().map(|h| h.sequence));
                return Ok(HistoryPage {
                    entries,
                    next_sequence,
                });
            }
            entries.push(self.head_locked(&decode(&reference)?)?);
        }
        Ok(HistoryPage {
            entries,
            next_sequence: None,
        })
    }
}
