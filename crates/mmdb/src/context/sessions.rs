//! A session's lifecycle: active, then expired or purged, then swept.
//!
//! Ending a session is a small tombstone batch: the session head takes its
//! new state and one more position of its own (no record sits there), so views
//! keyed on the position notice the change. Purging also advances the owner's
//! availability epoch, because records elsewhere may depend on this session,
//! and purges every memory that took a source from it. History and checkpoint
//! payloads are deleted afterwards, in bounded sweeps; a purged session's
//! sweep also erases the text its record headers carry (turn errors).

use super::history::turn_key;
use super::storage::*;
use super::*;
use crate::{Actor, Scope};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SessionHead {
    /// The session's position: its last record's sequence, plus one for an
    /// ended session (see the module documentation).
    pub(super) sequence: u64,
    pub(super) scope: Scope,
    pub(super) state: SessionState,
}

/// How far a sweep has deleted an ended session's payloads. Present from the
/// tombstone until the sweep finishes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SweepCursor {
    history_after: u64,
    history_done: bool,
}

#[derive(Clone, Copy)]
enum SessionEnd {
    Expire,
    Purge,
}

impl SessionEnd {
    /// The state a session moves to, `None` when it is already there, or an
    /// error when the request cannot apply: a purged session never expires.
    fn next(self, session: &str, state: SessionState, at_ms: i64) -> ContextResult<Option<SessionState>> {
        match (state, self) {
            (SessionState::Active, Self::Expire) => Ok(Some(SessionState::Expired { at_ms })),
            (SessionState::Active | SessionState::Expired { .. }, Self::Purge) => {
                Ok(Some(SessionState::Purged { at_ms }))
            }
            (SessionState::Expired { .. }, Self::Expire)
            | (SessionState::Purged { .. }, Self::Purge) => Ok(None),
            (SessionState::Purged { .. }, Self::Expire) => Err(ContextError::SessionInactive {
                session: session.to_owned(),
                state,
            }),
        }
    }
}

pub(super) fn session_head_key(owner: &str, session: &str) -> Vec<u8> {
    meta_key(TAG_HISTORY_HEAD, &session_key(owner, session))
}

fn sweep_key(owner: &str, session: &str) -> Vec<u8> {
    meta_key(TAG_SESSION_SWEEP, &session_key(owner, session))
}

pub(super) fn session_checkpoint_key(owner: &str, session: &str, checkpoint: &ContextRef) -> Vec<u8> {
    let mut key = meta_key(TAG_SESSION_CHECKPOINT, &session_key(owner, session));
    key.extend_from_slice(&checkpoint.id.0.to_be_bytes());
    key
}

/// The session a history or checkpoint record belongs to.
fn record_session(header: &RecordHeader) -> Option<&str> {
    header
        .history
        .as_ref()
        .map(|history| history.session.as_str())
        .or_else(|| header.checkpoint.as_ref().map(|checkpoint| checkpoint.session.as_str()))
}

impl ContextStore<'_> {
    pub(super) fn session_head_locked(&self, session: &str) -> ContextResult<Option<SessionHead>> {
        let head: Option<SessionHead> = self.get_meta(&session_head_key(&self.access.owner, session))?;
        if let Some(head) = &head {
            self.check_scope(&head.scope)?;
        }
        Ok(head)
    }

    /// A session's state without the scope check, for availability decisions
    /// about records the caller already holds. A session without history is active.
    pub(crate) fn session_state_locked(&self, session: &str) -> ContextResult<SessionState> {
        Ok(self
            .get_meta::<SessionHead>(&session_head_key(&self.access.owner, session))?
            .map_or(SessionState::Active, |head| head.state))
    }

    /// Whether the session of a history or checkpoint record is purged.
    pub(crate) fn session_purged_locked(&self, header: &RecordHeader) -> ContextResult<bool> {
        Ok(match record_session(header) {
            Some(session) => matches!(self.session_state_locked(session)?, SessionState::Purged { .. }),
            None => false,
        })
    }

    /// Refuses to read a payload its session's end has deleted, whether or not
    /// the sweep has reached it yet.
    pub(crate) fn require_content_locked(&self, header: &RecordHeader) -> ContextResult<()> {
        let Some(session) = record_session(header) else {
            return Ok(());
        };
        match self.session_state_locked(session)? {
            SessionState::Active => Ok(()),
            SessionState::Expired { .. } => Err(ContextError::Expired(header.pin.record.clone())),
            SessionState::Purged { .. } => Err(ContextError::Unavailable(header.pin.record.clone())),
        }
    }

    /// Refuses a write into a session that has ended.
    pub(crate) fn require_active_session_locked(&self, session: &str) -> ContextResult<()> {
        match self.session_state_locked(session)? {
            SessionState::Active => Ok(()),
            state => Err(ContextError::SessionInactive {
                session: session.to_owned(),
                state,
            }),
        }
    }

    /// A session's state. A session without history is active.
    pub fn session_state(&self, session: &str) -> ContextResult<SessionState> {
        validate_name(session, "session")?;
        let _guard = self.db.write_lock.lock();
        Ok(self
            .session_head_locked(session)?
            .map_or(SessionState::Active, |head| head.state))
    }

    /// Ends a session whose originals are to be deleted: it takes no new
    /// records and its payloads read as [`ContextError::Expired`], while its
    /// record headers and source edges stay, so dependents remain available.
    /// Requires no open turn in the session. Repeating it is a no-op; a purged
    /// session cannot expire. Run [`Self::sweep_session`] afterwards.
    pub fn expire_session(&self, session: &str) -> ContextResult<SessionState> {
        self.end_session(session, SessionEnd::Expire)
    }

    /// Withdraws a session: its records become unavailable in every view, and
    /// so do records elsewhere that took them as sources; every memory any
    /// revision of which came from it is purged. Requires no open turn
    /// in the session. Repeating it is a no-op; an expired session can still be
    /// purged. Run [`Self::sweep_session`] afterwards.
    pub fn purge_session(&self, session: &str) -> ContextResult<SessionState> {
        self.end_session(session, SessionEnd::Purge)
    }

    fn end_session(&self, session: &str, end: SessionEnd) -> ContextResult<SessionState> {
        self.check_session_authority(session)?;
        let _guard = self.db.write_lock.lock();
        let owner = &self.access.owner;
        let head = match self.session_head_locked(session)? {
            Some(head) => head,
            // A session that never had history still ends, so it stays closed to writes.
            None => {
                self.check_scope(&Scope::Personal)?;
                SessionHead {
                    sequence: 0,
                    scope: Scope::Personal,
                    state: SessionState::Active,
                }
            }
        };
        let Some(state) = end.next(session, head.state, crate::now_ms())? else {
            return Ok(head.state);
        };
        let from_active = head.state == SessionState::Active;
        if from_active {
            if let Some(entry) = self
                .parts
                .meta
                .prefix(meta_key(TAG_OPEN_TURN, &session_key(owner, session)))
                .next()
            {
                return Err(ContextError::TurnStillOpen(decode(&entry?.1)?));
            }
        }
        let mut batch = self.db.durable_batch();
        batch.insert(
            &self.parts.meta,
            session_head_key(owner, session),
            encode(&SessionHead {
                sequence: head.sequence.checked_add(1).ok_or(ContextError::BudgetExceeded)?,
                scope: head.scope,
                state,
            })?,
        );
        // An expired session already has a sweep under way or finished; a
        // purge sweeps from the start again, since it also scrubs headers.
        if from_active || matches!(end, SessionEnd::Purge) {
            batch.insert(
                &self.parts.meta,
                sweep_key(owner, session),
                encode(&SweepCursor::default())?,
            );
        }
        if matches!(end, SessionEnd::Purge) {
            let epoch = self.advance_availability_epoch(&mut batch)?;
            self.invalidate_checkpoint_payloads(&mut batch, epoch)?;
            self.purge_session_memories(&mut batch, session)?;
        }
        batch.commit()?;
        Ok(state)
    }

    /// Deletes the payloads of up to `max_records` records of an expired or
    /// purged session (its history first, then its checkpoints), holding the
    /// write lock only for that batch; for a purged session it also erases the
    /// turn errors its history headers and turn summaries carry. Call until it
    /// returns `Done`.
    pub fn sweep_session(&self, session: &str, max_records: usize) -> ContextResult<SweepProgress> {
        self.check_session_authority(session)?;
        if max_records == 0 || max_records > MAX_SWEEP_RECORDS {
            return Err(ContextError::InvalidInput(format!(
                "sweep 1..={MAX_SWEEP_RECORDS} records at a time"
            )));
        }
        let _guard = self.db.write_lock.lock();
        let owner = &self.access.owner;
        let state = self
            .session_head_locked(session)?
            .map_or(SessionState::Active, |head| head.state);
        if state == SessionState::Active {
            return Err(ContextError::InvalidInput(
                "only an expired or purged session is swept".into(),
            ));
        }
        let purged = matches!(state, SessionState::Purged { .. });
        let key = sweep_key(owner, session);
        let Some(mut cursor) = self.get_meta::<SweepCursor>(&key)? else {
            return Ok(SweepProgress::Done);
        };
        let mut batch = self.db.durable_batch();
        let mut budget = max_records;
        if !cursor.history_done {
            let prefix = meta_key(TAG_HISTORY_ORDER, &session_key(owner, session));
            let mut start = prefix.clone();
            start.extend_from_slice(&cursor.history_after.to_be_bytes());
            cursor.history_done = true;
            for entry in self.parts.meta.range(start.clone()..) {
                let (order, reference) = entry?;
                if !order.starts_with(&prefix) {
                    break;
                }
                if order.as_ref() == start.as_slice() {
                    continue;
                }
                if budget == 0 {
                    cursor.history_done = false;
                    break;
                }
                let record: ContextRef = decode(&reference)?;
                self.delete_payloads(&mut batch, &record)?;
                if purged {
                    self.scrub_headers(&mut batch, session, &record)?;
                }
                cursor.history_after = u64::from_be_bytes(
                    order[prefix.len()..]
                        .try_into()
                        .map_err(|_| ContextError::Corrupt("invalid history order key".into()))?,
                );
                budget -= 1;
            }
        }
        let mut done = cursor.history_done;
        if cursor.history_done {
            for entry in self
                .parts
                .meta
                .prefix(meta_key(TAG_SESSION_CHECKPOINT, &session_key(owner, session)))
            {
                let (index, reference) = entry?;
                if budget == 0 {
                    done = false;
                    break;
                }
                self.delete_payloads(&mut batch, &decode(&reference)?)?;
                batch.remove(&self.parts.meta, index);
                budget -= 1;
            }
        }
        if done {
            batch.remove(&self.parts.meta, key);
        } else {
            batch.insert(&self.parts.meta, key, encode(&cursor)?);
        }
        batch.commit()?;
        Ok(if done { SweepProgress::Done } else { SweepProgress::More })
    }

    /// Sessions whose end has not been swept yet, expired or purged.
    pub fn pending_sweeps(&self) -> ContextResult<Vec<String>> {
        if self.access.actor == Actor::Assistant || self.access.session.is_some() {
            return Err(ContextError::AccessDenied);
        }
        let _guard = self.db.write_lock.lock();
        let prefix = meta_key(TAG_SESSION_SWEEP, &owner_key(&self.access.owner));
        let mut sessions = Vec::new();
        for entry in self.parts.meta.prefix(prefix.clone()) {
            let (key, _) = entry?;
            let corrupt = || ContextError::Corrupt("invalid sweep cursor key".into());
            let tail = key.get(prefix.len()..).ok_or_else(corrupt)?;
            let length = tail.get(..4).and_then(|bytes| bytes.try_into().ok()).map(u32::from_be_bytes).ok_or_else(corrupt)?;
            if length as usize != tail.len() - 4 {
                return Err(corrupt());
            }
            sessions.push(String::from_utf8(tail[4..].to_vec()).map_err(|_| corrupt())?);
        }
        Ok(sessions)
    }

    /// Erases the text a purged session's history record carries outside its
    /// payload: the error a turn closed with, in every revision of the record
    /// and in the turn's summary.
    fn scrub_headers(&self, batch: &mut fjall::Batch, session: &str, record: &ContextRef) -> ContextResult<()> {
        let Some(head) = self.db.records.head(table_key(record))? else {
            return Ok(());
        };
        for revision in 1..=head.revision {
            let mut header = self.header_locked(&RecordPin { record: record.clone(), revision })?;
            let Some(history) = header.history.as_mut() else {
                continue;
            };
            let closes = matches!(history.turn, TurnMark::Close { .. });
            let (TurnMark::Close { outcome } | TurnMark::Once { outcome, .. }) = &mut history.turn else {
                continue;
            };
            if outcome.error.take().is_none() {
                continue;
            }
            if let (true, Some(run)) = (closes, history.turn_run.as_deref()) {
                let key = turn_key(&self.access.owner, session, run);
                if let Some(mut summary) = self.get_meta::<TurnSummary>(&key)? {
                    summary.outcome.error = None;
                    batch.insert(&self.parts.meta, key, encode(&summary)?);
                }
            }
            self.db.records.write(batch, table_key(record), revision, &header, None)?;
        }
        Ok(())
    }

    /// Deletes every payload revision of one record.
    pub(crate) fn delete_payloads(&self, batch: &mut fjall::Batch, record: &ContextRef) -> ContextResult<()> {
        for entry in self.db.records.payloads.prefix(table_key(record).into_bytes()) {
            batch.remove(&self.db.records.payloads, entry?.0);
        }
        Ok(())
    }

    /// Ending and sweeping a session belongs to the harness and the owner,
    /// never to a model, and stays within the handle's own session if it has one.
    fn check_session_authority(&self, session: &str) -> ContextResult<()> {
        validate_name(session, "session")?;
        if self.access.actor == Actor::Assistant
            || self.access.session.as_ref().is_some_and(|own| own != session)
        {
            return Err(ContextError::AccessDenied);
        }
        Ok(())
    }
}
