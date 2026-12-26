//! Ending a chat session in mmdb: what purging it would erase, the purge
//! itself (its child sessions end with it, first), and the bounded sweeps
//! that delete its payloads afterwards.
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

    /// Has the next `reads` reads of a session's open turns fail, as a store
    /// that cannot read them would (`open_runs`).
    #[cfg(test)]
    pub(crate) fn fail_next_open_runs(&self, reads: usize) {
        self.failing_open_runs.store(reads, std::sync::atomic::Ordering::SeqCst);
    }

    /// How many of the reads `fail_next_open_runs` set to fail are still to
    /// fail.
    #[cfg(test)]
    pub(crate) fn open_runs_failures_left(&self) -> usize {
        self.failing_open_runs.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether this read of a session's open turns is to fail
    /// (`fail_next_open_runs`).
    #[cfg(test)]
    fn take_failing_open_runs(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.failing_open_runs.try_update(SeqCst, SeqCst, |reads| reads.checked_sub(1)).is_ok()
    }

    /// The runs with a turn still open in `session`.
    pub(crate) async fn open_runs(&self, session: &str) -> anyhow::Result<Vec<String>> {
        #[cfg(test)]
        anyhow::ensure!(!self.take_failing_open_runs(), "the session's open turns could not be read");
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

    /// Expires a session in mmdb, after its child sessions that are still
    /// active (the deepest first, so an expiry cut short leaves the session
    /// active to expire again): their originals become unreadable at once and
    /// a sweep of their payloads is due; their records, sources and the
    /// memories taken from them stay. A child that has ended already (purged
    /// by a purge cut short) stays as it is. With `covered`, only while the
    /// session's position is still that one (nothing was written since it was
    /// distilled), checked before any child expires. Whether it expired;
    /// refused with `TurnStillOpen` while a turn is open in it or in a child.
    #[cfg(feature = "feature-memory")]
    pub(crate) async fn expire_session(&self, session: &str, covered: Option<u64>) -> anyhow::Result<bool> {
        let children = self.runtime.child_sessions_under(session)?;
        let (owned, ending) = (session.to_owned(), children.clone());
        let expired = self
            .call(self.access(None, Actor::System), move |store| {
                if let Some(position) = covered {
                    if store.history_position(&owned)? != position {
                        return Ok(false);
                    }
                }
                for child in &ending {
                    if store.session_state(child)? == SessionState::Active {
                        store.expire_session(child)?;
                    }
                }
                store.expire_session(&owned).map(|_| true)
            })
            .await?;
        self.forget_cached(children.iter().map(String::as_str).chain([session]));
        Ok(expired)
    }

    /// Purges a session in mmdb, after its child sessions (the deepest first,
    /// so a purge cut short leaves the session there to purge again): their
    /// records and every memory taken from them become unavailable at once,
    /// and a sweep of their payloads is due. Purging a child again does
    /// nothing. The sessions purged, the session last; refused with
    /// `TurnStillOpen` while a turn is open in it or in a child.
    pub(crate) async fn purge_session(&self, session: &str) -> anyhow::Result<Vec<String>> {
        let mut ending = self.runtime.child_sessions_under(session)?;
        ending.push(session.to_owned());
        let purging = ending.clone();
        self.call(self.access(None, Actor::System), move |store| {
            purging.iter().try_for_each(|ended| store.purge_session(ended).map(drop))
        })
        .await?;
        self.forget_cached(ending.iter().map(String::as_str));
        Ok(ending)
    }

    fn forget_cached<'a>(&self, sessions: impl IntoIterator<Item = &'a str>) {
        let mut cache = self.session_cache.lock().unwrap_or_else(|e| e.into_inner());
        for session in sessions {
            cache.remove(session);
        }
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
