//! Purging a chat session (M3 §2, §6): the preview the owner confirms, the
//! purge, and the copies of the session kept outside mmdb, which go with it.
//! mmdb owns the purge and the sweep of its payloads; each module listed in
//! [`SessionCopies::forget`] deletes its own rows.
use std::sync::Arc;

use miumiu_contracts::memory::MemoryView;
use miumiu_contracts::session::{PurgeBlocker, SessionFork, SessionPurgePreview, SessionPurgeReceipt};
use mmdb::context::SweepProgress;
use tokio_util::sync::CancellationToken;

use crate::harness::ledger::AttemptLedger;
use crate::runtime::chat_runtime::Runtime;
#[cfg(feature = "feature-memory")]
use crate::runtime::chat_runtime::SessionRuntime;
use crate::runtime::context::ContextCoordinator;
#[cfg(feature = "feature-memory")]
use crate::runtime::control_events::ControlEvents;
use crate::runtime::graph::GraphStore;
use crate::runtime::run::RunEngine;
use crate::runtime::store::RuntimeStore;
use crate::runtime::topic::TopicRegistry;

/// How long a failed sweep waits before it is tried again.
const SWEEP_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// Why a purge did not happen.
#[derive(Debug, thiserror::Error)]
pub enum PurgeRefusal {
    #[error("unknown session")]
    Unknown,
    #[error("the session has an active turn")]
    Busy,
    #[error("the session changed since the preview; preview it again")]
    PreviewChanged,
    #[error("the session cannot be purged until its turns, Works and workflows end")]
    Blocked(Vec<PurgeBlocker>),
}

/// The digest a purge is confirmed with: the session's position (it moves
/// with every record) and the memories it would erase, by revision.
fn confirmation_digest(session: &str, position: u64, memories: &[MemoryView]) -> String {
    let mut erased: Vec<(&str, u64)> = memories.iter().map(|m| (m.id.as_str(), m.revision)).collect();
    erased.sort();
    let facts = serde_json::json!({ "session": session, "position": position, "memories": erased });
    blake3::hash(facts.to_string().as_bytes()).to_hex().to_string()
}

/// What keeps a chat session from ending, by purge or by expiry: a turn
/// still open in it, a Work it authorized that has not ended, and a workflow
/// run in it still going; the same in each of its child sessions, which end
/// with it (a child call's turn stays open while its attempt is in doubt,
/// and mmdb ends no session with a turn open). The default session may end
/// too: the next request for it gets a fresh one.
pub(crate) struct SessionEndGuard {
    context: Arc<ContextCoordinator>,
    store: Arc<RuntimeStore>,
    #[cfg(feature = "feature-work")]
    work: Option<Arc<crate::work::WorkRuntime>>,
}

impl SessionEndGuard {
    pub(crate) fn new(
        context: Arc<ContextCoordinator>,
        store: Arc<RuntimeStore>,
        #[cfg(feature = "feature-work")] work: Option<Arc<crate::work::WorkRuntime>>,
    ) -> Self {
        Self {
            context,
            store,
            #[cfg(feature = "feature-work")]
            work,
        }
    }

    /// The session's blockers, then its child sessions'.
    pub(crate) async fn blockers(&self, session: &str) -> anyhow::Result<Vec<PurgeBlocker>> {
        let mut blockers = self.blockers_in(session).await?;
        for child in self.store.child_sessions_under(session)? {
            blockers.extend(self.blockers_in(&child).await?);
        }
        Ok(blockers)
    }

    async fn blockers_in(&self, session: &str) -> anyhow::Result<Vec<PurgeBlocker>> {
        let mut blockers: Vec<PurgeBlocker> = self
            .context
            .open_runs(session)
            .await?
            .into_iter()
            .map(|run_id| PurgeBlocker::OpenTurn { run_id })
            .collect();
        #[cfg(feature = "feature-work")]
        if let Some(work) = &self.work {
            let works = work.unfinished_authorized_by(session)?;
            blockers.extend(works.into_iter().map(|id| PurgeBlocker::Work { work_id: id.to_string() }));
        }
        let graphs = GraphStore::new(self.store.clone()).unfinished_runs(session)?;
        blockers.extend(graphs.into_iter().map(|run| PurgeBlocker::GraphRun { run_id: run.run_id }));
        Ok(blockers)
    }
}

/// What became of an attempt to expire a session.
#[cfg(feature = "feature-memory")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Expiry {
    Expired,
    /// Something must end first; see [`SessionEndGuard`].
    Blocked(Vec<PurgeBlocker>),
    /// A turn is being admitted or runs in the live session.
    Busy,
    /// A record was written after the session was distilled.
    Moved,
}

/// Expires idle chat sessions (M3 §5): it keeps the title and preview the
/// session list shows, ends the session and its child sessions in mmdb,
/// wakes the sweep of their originals and tells clients the session list
/// changed. The memories taken from them stay.
#[cfg(feature = "feature-memory")]
pub(crate) struct SessionExpirer {
    guard: SessionEndGuard,
    sessions: Arc<SessionRuntime>,
    sweeper: Arc<SessionSweeper>,
    events: ControlEvents,
}

#[cfg(feature = "feature-memory")]
impl SessionExpirer {
    pub(crate) fn new(
        guard: SessionEndGuard,
        sessions: Arc<SessionRuntime>,
        sweeper: Arc<SessionSweeper>,
        events: ControlEvents,
    ) -> Self {
        Self { guard, sessions, sweeper, events }
    }

    /// Expires `session` unless something keeps it; with `covered`, only
    /// while its position is still that one. The live session, if loaded,
    /// admits no turn meanwhile and is dropped afterwards.
    pub(crate) async fn expire(&self, session: &str, covered: Option<u64>) -> anyhow::Result<Expiry> {
        let live = self.sessions.get_session(session).await;
        let _history = match &live {
            Some(live) => match live.try_lock_history() {
                Some(guard) => Some(guard),
                None => return Ok(Expiry::Busy),
            },
            None => None,
        };
        let blockers = self.guard.blockers(session).await?;
        if !blockers.is_empty() {
            return Ok(Expiry::Blocked(blockers));
        }
        self.guard.store.freeze_chat_session(session).await?;
        if !self.guard.context.expire_session(session, covered).await? {
            return Ok(Expiry::Moved);
        }
        drop(_history);
        self.sessions.drop_session(session).await;
        self.sweeper.wake();
        self.events.sessions_changed().await;
        Ok(Expiry::Expired)
    }
}

/// Where a chat session has copies outside mmdb.
pub(crate) struct SessionCopies {
    store: Arc<RuntimeStore>,
    ledger: AttemptLedger,
    topics: Arc<TopicRegistry>,
}

impl SessionCopies {
    pub(crate) fn new(store: Arc<RuntimeStore>, ledger: AttemptLedger, topics: Arc<TopicRegistry>) -> Self {
        Self { store, ledger, topics }
    }

    /// Deletes a purged session's copies: its queued inputs and the ledger's
    /// projections first (a restart would replay them into the session), then
    /// the ledger's answers, its topics, Work intake, the distiller's plan and
    /// watermark, finished workflow runs, run records and the session record.
    /// Repeating it does nothing more.
    pub(crate) fn forget(&self, session: &str) -> anyhow::Result<()> {
        let state = self.store.state();
        crate::harness::inbox::forget_session(state, session)?;
        self.ledger.forget_session(session)?;
        self.topics.clear_session(session)?;
        #[cfg(feature = "feature-work")]
        crate::work::intake::forget_session(state, session)?;
        #[cfg(feature = "feature-memory")]
        crate::memory::upkeep::forget_session(state, session)?;
        GraphStore::new(self.store.clone()).forget_session(session)?;
        RunEngine::new(self.store.clone()).forget_session(session)?;
        self.store.forget_chat_session(session)
    }
}

/// Finishes ended sessions in the background: a purged session first loses
/// its copies, then mmdb deletes its payloads in bounded batches. mmdb's sweep
/// cursors carry the work across restarts.
pub(crate) struct SessionSweeper {
    context: Arc<ContextCoordinator>,
    copies: SessionCopies,
    wake: tokio::sync::Notify,
}

impl SessionSweeper {
    pub(crate) fn new(context: Arc<ContextCoordinator>, copies: SessionCopies) -> Arc<Self> {
        Arc::new(Self { context, copies, wake: tokio::sync::Notify::new() })
    }

    /// At startup, before anything replays into sessions: the purges the last
    /// process confirmed lose their copies.
    pub(crate) async fn forget_copies_of_pending_purges(&self) -> anyhow::Result<()> {
        for (session, purged) in self.context.pending_sweeps().await? {
            if purged {
                self.copies.forget(&session)?;
            }
        }
        Ok(())
    }

    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    async fn finish(&self, stop: &CancellationToken) -> anyhow::Result<()> {
        for (session, purged) in self.context.pending_sweeps().await? {
            if purged {
                self.copies.forget(&session)?;
            }
            while !stop.is_cancelled() && self.context.sweep_batch(&session).await? == SweepProgress::More {}
        }
        Ok(())
    }

    /// Sweeps until `stop`, then whenever woken; a failed sweep is retried
    /// after [`SWEEP_RETRY`] and at the next start.
    pub(crate) fn spawn(self: Arc<Self>, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                if let Err(error) = self.finish(&stop).await {
                    tracing::warn!("sweeping ended sessions failed; retrying later: {error:#}");
                }
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(SWEEP_RETRY) => {}
                }
            }
        })
    }
}

impl Runtime {
    /// Expires idle sessions for the memory upkeep tests, as the composition
    /// root wires it.
    #[cfg(all(test, feature = "feature-memory"))]
    pub(crate) fn session_expirer(&self) -> SessionExpirer {
        SessionExpirer::new(
            self.session_end_guard(),
            self.session_runtime.clone(),
            self.session_sweeper.clone(),
            self.control_events().clone(),
        )
    }

    fn session_end_guard(&self) -> SessionEndGuard {
        SessionEndGuard::new(
            self.context.clone(),
            self.store.clone(),
            #[cfg(feature = "feature-work")]
            self.work().ok().cloned(),
        )
    }

    /// What purging a chat session would do, and the digest that confirms it.
    pub async fn purge_preview(&self, session: &str) -> anyhow::Result<SessionPurgePreview> {
        if !self.store.is_chat_session(session)? || self.context.is_purged(session).await? {
            return Err(PurgeRefusal::Unknown.into());
        }
        let facts = self.context.purge_facts(session).await?;
        if facts.position == 0 && self.store.get_chat_session_summary(session).await?.is_none() {
            return Err(PurgeRefusal::Unknown.into());
        }
        let blockers = self.session_end_guard().blockers(session).await?;
        let mut forks = Vec::new();
        for (session_id, title) in self.store.forks_of(session)? {
            if !self.context.is_purged(&session_id).await? {
                forks.push(SessionFork { session_id, title });
            }
        }
        Ok(SessionPurgePreview {
            session_id: session.to_owned(),
            digest: confirmation_digest(session, facts.position, &facts.memories),
            memories: facts.memories,
            forks,
            blockers,
        })
    }

    /// Purges a chat session whose preview `digest` still holds, with its
    /// child sessions: mmdb makes their records and memories unavailable,
    /// their copies here are deleted, the live session is dropped and the
    /// sweep of their payloads starts.
    pub async fn purge_session(&self, session: &str, digest: &str) -> anyhow::Result<SessionPurgeReceipt> {
        let live = self.get_session(session).await;
        let _history = match &live {
            Some(live) => Some(live.try_lock_history().ok_or(PurgeRefusal::Busy)?),
            None => None,
        };
        let preview = self.purge_preview(session).await?;
        if !preview.blockers.is_empty() {
            return Err(PurgeRefusal::Blocked(preview.blockers).into());
        }
        if preview.digest != digest {
            return Err(PurgeRefusal::PreviewChanged.into());
        }
        // Its child sessions are purged first, then it.
        let purged = self.context.purge_session(session).await?;
        // The live session goes first: nothing new is admitted into it after this.
        drop(_history);
        self.drop_session(session).await;
        // Should this fail, the sweeper deletes the copies before it sweeps.
        for ended in &purged {
            self.session_sweeper.copies.forget(ended)?;
        }
        self.session_sweeper.wake();
        Ok(SessionPurgeReceipt { session_id: session.to_owned(), memories_erased: preview.memories.len() })
    }
}
