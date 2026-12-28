//! Memory upkeep (M3 §4, §5): one background task distills chat sessions
//! into memories and expires the ones left idle. Each chat session has a watermark: every record up to it has
//! been considered. A round reads the settled records past it, asks the
//! distiller once, persists the validated changes as a plan, writes them
//! idempotently and then moves the watermark. A leftover plan is always
//! written before a session distills again, so a crash anywhere in a round
//! writes each change exactly once.
//!
//! Persisted in StateStore namespace `memory.distill_v1`: `plan/{session}`
//! and `watermark/{session}`. Purging a session deletes both
//! ([`forget_session`]).
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mmdb::context::SessionState;
use mmdb::StateMutation;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::memory::distill::{self, validate, Change, Class, KnownMemory, DistillError, DistillInput, MemoryDistiller};
use plugin_config::MemoryConfig;
use mmdb::context::{MemoryClass, MemoryOrigin};
use crate::runtime::context::{
    operation_id, ContextCoordinator, DistillRecord, DistillSource, DistilledChange, DistilledWrite,
};
use crate::runtime::session_purge::{Expiry, SessionExpirer};
use crate::runtime::store::RuntimeStore;
use crate::tools::registry::ToolRegistry;

use super::distill_state::{forget_session, plan_key, watermark_key, NS};
const TICK: Duration = Duration::from_secs(60);
/// The window's record texts together.
const WINDOW_TEXT_BYTES: usize = 32 * 1024;
/// The current memories a round shows the distiller, by class.
const PERSONAL_SHOWN_BYTES: usize = 8 * 1024;
const KNOWLEDGE_SHOWN_BYTES: usize = 8 * 1024;
/// Rounds one session may run in one tick while it catches up.
const ROUNDS_PER_TICK: usize = 4;
/// A session whose round failed waits this long, doubling per failure.
const RETRY_BASE_MS: i64 = 60_000;
const RETRY_MAX_MS: i64 = 60 * 60_000;
const DAY_MS: i64 = 24 * 60 * 60_000;

/// The changes of one round, persisted before any is written.
#[derive(Debug, Serialize, Deserialize)]
struct Plan {
    /// The watermark the round started from and the one it moves to.
    from: u64,
    through: u64,
    /// Names the plan; each change's operation id derives from it.
    digest: String,
    changes: Vec<DistilledChange>,
}

impl Plan {
    fn new(session: &str, from: u64, through: u64, changes: Vec<DistilledChange>) -> Self {
        let facts = serde_json::json!({ "session": session, "from": from, "through": through, "changes": changes });
        let digest = blake3::hash(facts.to_string().as_bytes()).to_hex().to_string();
        Self { from, through, digest, changes }
    }

    fn operation(&self, index: usize) -> mmdb::OperationId {
        operation_id(&format!("{NS}:{}:{index}", self.digest))
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Watermark {
    through: u64,
}

/// What one round did.
enum Step {
    /// The watermark moved, with or without changes.
    Advanced,
    /// No trusted route: nothing was sent.
    Untrusted,
    Failed(anyhow::Error),
}

/// A session waiting out failed rounds.
#[derive(Clone, Copy)]
struct Retry {
    failures: u32,
    at_ms: i64,
}

pub(crate) struct MemoryUpkeep {
    context: Arc<ContextCoordinator>,
    store: Arc<RuntimeStore>,
    distiller: Arc<dyn MemoryDistiller>,
    tools: Arc<ToolRegistry>,
    config: MemoryConfig,
    expirer: SessionExpirer,
    /// Sessions a round is running for: at most one per session.
    in_flight: Mutex<HashSet<String>>,
    retries: Mutex<HashMap<String, Retry>>,
    /// Sessions already logged as having no trusted route.
    untrusted: Mutex<HashSet<String>>,
}

/// Holds a session's single-flight slot until dropped.
struct Flight<'a> {
    upkeep: &'a MemoryUpkeep,
    session: String,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.upkeep.in_flight.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.session);
    }
}

impl MemoryUpkeep {
    pub(crate) fn new(
        context: Arc<ContextCoordinator>,
        store: Arc<RuntimeStore>,
        distiller: Arc<dyn MemoryDistiller>,
        tools: Arc<ToolRegistry>,
        config: MemoryConfig,
        expirer: SessionExpirer,
    ) -> Arc<Self> {
        Arc::new(Self {
            context,
            store,
            distiller,
            tools,
            config,
            expirer,
            in_flight: Mutex::default(),
            retries: Mutex::default(),
            untrusted: Mutex::default(),
        })
    }

    /// Writes the plans a previous process left, then ticks every minute
    /// until `stop`. Stopping mid-round is safe: the plan stays and is
    /// written at the next start.
    pub(crate) fn spawn(self: Arc<Self>, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if let Err(error) = self.recover().await {
                tracing::warn!("writing leftover memory plans failed; each session retries before it distills: {error:#}");
            }
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(TICK) => {}
                }
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = self.run_once(chrono::Utc::now().timestamp_millis()) => {}
                }
            }
        })
    }

    /// Writes every leftover plan.
    pub(crate) async fn recover(&self) -> anyhow::Result<()> {
        let sessions: Vec<String> = self
            .store
            .state()
            .scan_prefix(NS, b"plan/", usize::MAX)?
            .into_iter()
            .filter_map(|entry| String::from_utf8(entry.key).ok()?.strip_prefix("plan/").map(str::to_owned))
            .collect();
        for session in sessions {
            let Some(_flight) = self.claim(&session) else { continue };
            self.write_plan(&session).await?;
        }
        Ok(())
    }

    /// One tick at `now_ms`: every chat session not already in a round is
    /// distilled when due and expired once decayed. A failing session is
    /// logged and retried later.
    pub(crate) async fn run_once(&self, now_ms: i64) {
        let sessions = match self.store.chat_session_activity() {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::warn!("listing chat sessions for memory upkeep failed: {error:#}");
                return;
            }
        };
        for (session, active_at_ms) in sessions {
            let Some(_flight) = self.claim(&session) else { continue };
            if let Err(error) = self.upkeep_session(&session, active_at_ms, now_ms).await {
                tracing::warn!(session = %session, "memory upkeep failed; retrying later: {error:#}");
                self.failed(&session, now_ms);
            }
        }
    }

    /// Every record of `session` up to here has been considered.
    pub(crate) fn watermark(&self, session: &str) -> anyhow::Result<u64> {
        Ok(self.watermark_entry(session)?.map_or(0, |(watermark, _)| watermark.through))
    }

    fn claim(&self, session: &str) -> Option<Flight<'_>> {
        let fresh = self.in_flight.lock().unwrap_or_else(|e| e.into_inner()).insert(session.to_owned());
        fresh.then(|| Flight { upkeep: self, session: session.to_owned() })
    }

    /// One session's step in a tick. A session that is no longer active is
    /// left alone. Otherwise its leftover plan is written first; then it
    /// distills when idle for `idleMinutes`, after `turns` closed chat turns,
    /// or once decayed; then, idle past `decayAfterDays`, it expires: with
    /// distillation on only when the watermark covers its last record.
    /// `active_at_ms` is when its session record last saw activity.
    async fn upkeep_session(&self, session: &str, active_at_ms: u64, now_ms: i64) -> anyhow::Result<()> {
        if self.context.session_state(session).await? != SessionState::Active {
            return Ok(());
        }
        self.write_plan(session).await?;
        let watermark = self.watermark(session)?;
        let activity = self.context.distill_activity(session, watermark).await?;
        let idle_ms = now_ms.saturating_sub(activity.last_record_ms.unwrap_or(0).max(active_at_ms as i64));
        let decay = self.config.decay_after_days;
        let decayed = decay > 0 && idle_ms >= i64::from(decay) * DAY_MS;
        let due = decayed
            || idle_ms >= i64::from(self.config.distill.idle_minutes) * 60_000
            || activity.closed_chat_turns >= self.config.distill.turns as usize;
        if self.config.distill.enabled && due && activity.settled > watermark && !self.waiting(session, now_ms) {
            self.catch_up(session, watermark, activity.settled, now_ms).await?;
        }
        if decayed {
            self.expire(session).await?;
        }
        Ok(())
    }

    /// Expires a decayed session. With distillation on it must have been
    /// distilled to its last record first; it is tried again next tick.
    async fn expire(&self, session: &str) -> anyhow::Result<()> {
        let covered = if self.config.distill.enabled {
            let watermark = self.watermark(session)?;
            let position = self.context.distill_activity(session, watermark).await?.position;
            if watermark < position {
                return Ok(());
            }
            Some(position)
        } else {
            None
        };
        match self.expirer.expire(session, covered).await? {
            Expiry::Expired => tracing::info!(session = %session, "expired an idle chat session; its memories stay"),
            not_yet => tracing::debug!(session = %session, ?not_yet, "an idle chat session does not expire yet"),
        }
        Ok(())
    }

    /// Runs rounds until the watermark reaches the settled records, a round
    /// fails, or [`ROUNDS_PER_TICK`] ran.
    async fn catch_up(&self, session: &str, mut watermark: u64, mut settled: u64, now_ms: i64) -> anyhow::Result<()> {
        for _ in 0..ROUNDS_PER_TICK {
            if settled <= watermark {
                return Ok(());
            }
            match self.round(session, watermark, settled).await? {
                Step::Advanced => self.succeeded(session),
                Step::Untrusted => {
                    if self.untrusted.lock().unwrap_or_else(|e| e.into_inner()).insert(session.to_owned()) {
                        tracing::info!(session = %session, "not distilling: no route trusted with session content (llm.routing.memory or general, llm.memoryInference.trustedProviders)");
                    }
                    self.failed(session, now_ms);
                    return Ok(());
                }
                Step::Failed(error) => {
                    tracing::warn!(session = %session, "memory distillation failed; retrying later: {error:#}");
                    self.failed(session, now_ms);
                    return Ok(());
                }
            }
            watermark = self.watermark(session)?;
            settled = self.context.distill_activity(session, watermark).await?.settled;
        }
        Ok(())
    }

    /// One round from `watermark` up to at most `settled`.
    async fn round(&self, session: &str, watermark: u64, settled: u64) -> anyhow::Result<Step> {
        let step = self.prepare(session, watermark, settled).await?;
        if matches!(step, Step::Advanced) {
            self.write_plan(session).await?;
        }
        Ok(step)
    }

    /// The first half of a round: reads the window, asks the distiller and
    /// persists the plan, or moves the watermark when nothing changes.
    async fn prepare(&self, session: &str, watermark: u64, settled: u64) -> anyhow::Result<Step> {
        let tools = self.tools.clone();
        let distillable = move |name: &str| tools.distillable(name);
        let window = self
            .context
            .distill_window(session, watermark, settled, WINDOW_TEXT_BYTES, &distillable)
            .await?;
        let changes = if window.records.is_empty() {
            Vec::new()
        } else {
            match self.propose(session, window.records).await? {
                Ok(changes) => changes,
                Err(DistillError::Untrusted) => return Ok(Step::Untrusted),
                Err(DistillError::Failed(error)) => return Ok(Step::Failed(error)),
            }
        };
        if changes.is_empty() {
            self.advance(session, window.through).await?;
        } else {
            self.persist(session, &Plan::new(session, watermark, window.through, changes)).await?;
        }
        Ok(Step::Advanced)
    }

    /// Stops a round of `session` where a crash after persisting its plan would.
    #[cfg(test)]
    pub(crate) async fn prepare_only(&self, session: &str) -> anyhow::Result<()> {
        let watermark = self.watermark(session)?;
        let settled = self.context.distill_activity(session, watermark).await?.settled;
        self.prepare(session, watermark, settled).await.map(|_| ())
    }

    /// Asks the distiller about `records` and keeps the valid changes.
    async fn propose(
        &self,
        session: &str,
        records: Vec<DistillRecord>,
    ) -> anyhow::Result<Result<Vec<DistilledChange>, DistillError>> {
        let query: Vec<&str> = records
            .iter()
            .filter(|record| record.source != DistillSource::Assistant)
            .map(|record| record.text.as_str())
            .collect();
        let (mut memories, knowledge) = self
            .context
            .distill_memories(&query.join("\n"), PERSONAL_SHOWN_BYTES, KNOWLEDGE_SHOWN_BYTES)
            .await?;
        memories.extend(knowledge);
        let (pins, records): (Vec<_>, _) = records.into_iter()
            .map(|r| (r.pin, distill::DistillRecord { source: r.source, text: r.text }))
            .unzip();
        let (targets, memories): (Vec<_>, _) = memories.into_iter().map(|m| {
            let class = match m.body.class {
                MemoryClass::Personal => Class::Personal,
                MemoryClass::Knowledge => Class::Knowledge,
            };
            (m.pin, KnownMemory { class, owner: m.body.origin == MemoryOrigin::Owner, text: m.body.text })
        }).unzip();
        let input = DistillInput { records, memories };
        let proposed = match self.distiller.propose(&input).await {
            Ok(proposed) => proposed,
            Err(error) => return Ok(Err(error)),
        };
        let (changes, dropped) = validate(&input, proposed);
        for (index, reason) in dropped {
            tracing::info!(session = %session, change = index, ?reason, "dropped a proposed memory change");
        }
        let resolve = |indices: Vec<usize>| indices.into_iter().map(|i| pins[i].clone()).collect();
        let changes = changes.into_iter().map(|change| match change {
            Change::Add { class, text, sources } => DistilledChange::Add {
                class: match class {
                    Class::Personal => MemoryClass::Personal,
                    Class::Knowledge => MemoryClass::Knowledge,
                },
                text,
                sources: resolve(sources),
            },
            Change::Update { memory, text, sources } => DistilledChange::Update {
                memory: targets[memory].record.clone(),
                expected_revision: targets[memory].revision,
                text,
                sources: resolve(sources),
            },
            Change::Forget { memory } => DistilledChange::Forget {
                memory: targets[memory].record.clone(),
                expected_revision: targets[memory].revision,
            },
        }).collect();
        Ok(Ok(changes))
    }

    /// Persists a round's plan; a purge racing it deletes it again.
    async fn persist(&self, session: &str, plan: &Plan) -> anyhow::Result<()> {
        self.store.state().apply(
            NS,
            vec![StateMutation::Put {
                key: plan_key(session),
                value: serde_json::to_value(plan)?,
                expected_revision: Some(0),
            }],
        )?;
        self.forget_if_purged(session).await.map(|_| ())
    }

    /// Writes `session`'s plan, if it has one, then moves the watermark and
    /// deletes the plan in one step. A change mmdb refuses as things stand
    /// now (a revision conflict, an erased memory or source) is dropped; any
    /// other failure leaves the plan to be written again.
    async fn write_plan(&self, session: &str) -> anyhow::Result<()> {
        let state = self.store.state();
        let Some(entry) = state.get(NS, plan_key(session))? else { return Ok(()) };
        if self.forget_if_purged(session).await? {
            return Ok(());
        }
        let plan: Plan = serde_json::from_value(entry.value)?;
        for (index, change) in plan.changes.iter().enumerate() {
            if let DistilledWrite::Refused(error) = self.context.write_distilled(plan.operation(index), change.clone()).await? {
                tracing::info!(session = %session, change = index, "dropped a memory change mmdb refused: {error}");
            }
        }
        let watermark_revision = self.watermark_entry(session)?.map_or(0, |(_, revision)| revision);
        let committed = state.apply(
            NS,
            vec![
                StateMutation::Delete { key: plan_key(session), expected_revision: Some(entry.revision) },
                StateMutation::Put {
                    key: watermark_key(session),
                    value: serde_json::to_value(Watermark { through: plan.through })?,
                    expected_revision: Some(watermark_revision),
                },
            ],
        );
        match committed {
            Err(mmdb::core::Error::StateRevisionConflict { .. }) if self.forget_if_purged(session).await? => Ok(()),
            other => Ok(other?),
        }
    }

    /// Moves the watermark over a round without changes; a purge racing it
    /// deletes it again.
    async fn advance(&self, session: &str, through: u64) -> anyhow::Result<()> {
        let revision = self.watermark_entry(session)?.map_or(0, |(_, revision)| revision);
        self.store.state().apply(
            NS,
            vec![StateMutation::Put {
                key: watermark_key(session),
                value: serde_json::to_value(Watermark { through })?,
                expected_revision: Some(revision),
            }],
        )?;
        self.forget_if_purged(session).await.map(|_| ())
    }

    /// Deletes the rows of a session purged meanwhile; whether it was.
    async fn forget_if_purged(&self, session: &str) -> anyhow::Result<bool> {
        if !matches!(self.context.session_state(session).await?, SessionState::Purged { .. }) {
            return Ok(false);
        }
        forget_session(self.store.state(), session)?;
        Ok(true)
    }

    fn watermark_entry(&self, session: &str) -> anyhow::Result<Option<(Watermark, u64)>> {
        self.store
            .state()
            .get(NS, watermark_key(session))?
            .map(|entry| Ok((serde_json::from_value(entry.value)?, entry.revision)))
            .transpose()
    }

    fn waiting(&self, session: &str, now_ms: i64) -> bool {
        self.retries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session)
            .is_some_and(|retry| now_ms < retry.at_ms)
    }

    fn failed(&self, session: &str, now_ms: i64) {
        let mut retries = self.retries.lock().unwrap_or_else(|e| e.into_inner());
        let failures = retries.get(session).map_or(0, |retry| retry.failures).saturating_add(1);
        let delay = RETRY_BASE_MS.saturating_mul(1 << (failures - 1).min(10)).min(RETRY_MAX_MS);
        retries.insert(session.to_owned(), Retry { failures, at_ms: now_ms.saturating_add(delay) });
    }

    fn succeeded(&self, session: &str) {
        self.retries.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        self.untrusted.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
    }
}

#[cfg(test)]
mod tests;
