//! Ending a chat session in mmdb: what purging it would erase, the purge
//! itself, and the bounded sweeps that delete its payloads afterwards.
use super::*;
use miumiu_contracts::memory as wire;

/// Records deleted per sweep batch; each batch holds mmdb's write lock.
const SWEEP_BATCH: usize = 256;

/// What purging a session would do in mmdb, as it stands now.
pub(crate) struct PurgeFacts {
    /// The session's position: it moves with every record, and with its end.
    pub position: u64,
    /// The memories it would erase, forgotten ones included.
    pub memories: Vec<wire::MemoryView>,
}

impl ContextCoordinator {
    pub(crate) async fn session_state(&self, session: &str) -> anyhow::Result<SessionState> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| store.session_state(&session))
            .await
    }

    pub(crate) async fn is_purged(&self, session: &str) -> anyhow::Result<bool> {
        Ok(matches!(self.session_state(session).await?, SessionState::Purged { .. }))
    }

    pub(crate) async fn purge_facts(&self, session: &str) -> anyhow::Result<PurgeFacts> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            let position = store.history_position(&session)?;
            let mut memories = Vec::new();
            let mut after = None;
            loop {
                let page = store.memories_from_session(&session, after.as_ref(), 100)?;
                memories.extend(page.memories.iter().map(super::memories::view));
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            Ok(PurgeFacts { position, memories })
        })
        .await
    }

    /// The runs with a turn still open in `session`.
    pub(crate) async fn open_runs(&self, session: &str) -> anyhow::Result<Vec<String>> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            let mut open_runs = Vec::new();
            let mut after = None;
            loop {
                let page = store.open_turns(Some(&session), after.as_ref(), 100)?;
                open_runs.extend(page.turns.into_iter().map(|turn| turn.run));
                match page.next {
                    Some(next) => after = Some(next),
                    None => return Ok(open_runs),
                }
            }
        })
        .await
    }

    /// Expires a session in mmdb: its originals become unreadable at once and
    /// a sweep of its payloads is due; its records, sources and the memories
    /// taken from it stay. With `covered`, only while the session's position
    /// is still that one (nothing was written since it was distilled).
    /// Whether it expired; refused with `TurnStillOpen` while a turn is open.
    #[cfg(feature = "feature-memory")]
    pub(crate) async fn expire_session(&self, session: &str, covered: Option<u64>) -> anyhow::Result<bool> {
        let owned = session.to_owned();
        let expired = self
            .call(self.access(None, Actor::System), move |store| {
                if let Some(position) = covered {
                    if store.history_position(&owned)? != position {
                        return Ok(false);
                    }
                }
                store.expire_session(&owned).map(|_| true)
            })
            .await?;
        self.session_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        Ok(expired)
    }

    /// Purges a session in mmdb: its records and every memory taken from it
    /// become unavailable at once, and a sweep of its payloads is due.
    /// Refused with `TurnStillOpen` while a turn is open in it.
    pub(crate) async fn purge_session(&self, session: &str) -> anyhow::Result<()> {
        let owned = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| store.purge_session(&owned))
            .await?;
        self.session_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        Ok(())
    }

    /// Ended sessions whose payloads are not all deleted yet, and whether each
    /// was purged (rather than expired).
    pub(crate) async fn pending_sweeps(&self) -> anyhow::Result<Vec<(String, bool)>> {
        self.call(self.access(None, Actor::System), |store| {
            store
                .pending_sweeps()?
                .into_iter()
                .map(|session| {
                    let purged = matches!(store.session_state(&session)?, SessionState::Purged { .. });
                    Ok((session, purged))
                })
                .collect()
        })
        .await
    }

    /// Deletes one bounded batch of an ended session's payloads.
    pub(crate) async fn sweep_batch(&self, session: &str) -> anyhow::Result<SweepProgress> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| store.sweep_session(&session, SWEEP_BATCH))
            .await
    }
}
