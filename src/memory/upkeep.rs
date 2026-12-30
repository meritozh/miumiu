//! One worker serializes ticks. A plan is built outside MMDB, then the
//! kernel commits all revisions and the watermark in one transaction.
//! After interruption a fresh worker resumes at the committed sequence.
use super::{
    distill::{
        validate, Change, DistillError, DistillInput, DistillSource, KnownMemory, MemoryDistiller,
    },
    window::Window,
};
use crate::{
    kernel::{
        memory::{Distillation, DistilledChange, Memory, MergeBasis},
        ports::{Clock, SystemClock},
        Error as KernelError, Kernel, SessionSummary,
    },
    llm::router::LlmRouter,
    tools::registry::ToolRegistry,
};
use miumiu_core::{
    alignment::{FactClass, Scope},
    decide::Rejection,
    memory::{DistillationErrorKind, DistillationFailure, DistillationHealth},
    profiles::KNOWLEDGE_MEMORY,
    session::{Seq, SessionId, SessionKind},
};
use plugin_config::MemoryConfig;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const MINUTE: u64 = 60_000;
const DAY: u64 = 24 * 60 * MINUTE;
const ROUNDS_PER_TICK: usize = 4;
const CLASS_BYTES: usize = 8 * 1024;
const QUERY_BYTES: usize = 4096;

#[derive(Clone, Copy)]
struct Retry {
    delay: u64,
    at: u64,
}

enum Progress {
    Distilled,
    CaughtUp,
    Waiting,
}

fn classify(error: &anyhow::Error) -> DistillationErrorKind {
    error
        .downcast_ref::<DistillError>()
        .map_or(DistillationErrorKind::Storage, DistillError::kind)
}

fn is_benign_race(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<KernelError>(),
        Some(KernelError::NotFound | KernelError::Rejected(Rejection::Stale | Rejection::Busy))
    )
}

pub struct MemoryUpkeep {
    health: watch::Sender<DistillationHealth>,
    last_streak_since: u64,
    distiller: Arc<dyn MemoryDistiller>,
    tools: Arc<ToolRegistry>,
    config: MemoryConfig,
    retries: HashMap<SessionId, Retry>,
}

impl MemoryUpkeep {
    pub fn new(router: Arc<LlmRouter>, tools: Arc<ToolRegistry>, config: MemoryConfig) -> Self {
        Self {
            health: watch::channel(DistillationHealth::default()).0,
            last_streak_since: 0,
            distiller: router,
            tools,
            config,
            retries: HashMap::new(),
        }
    }

    pub fn health(&self) -> watch::Receiver<DistillationHealth> {
        self.health.subscribe()
    }

    pub async fn run(mut self, kernel: Arc<Kernel>, stop: CancellationToken) {
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(MINUTE)) => {}
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                result = self.run_once(&kernel, SystemClock.now_ms()) => {
                    if let Err(error) = result {
                        tracing::warn!("cannot list sessions for memory upkeep: {error:#}");
                    }
                }
            }
        }
    }

    pub(crate) async fn run_once(&mut self, kernel: &Kernel, now: u64) -> anyhow::Result<()> {
        let sessions = match kernel.sessions().await {
            Ok(sessions) => sessions,
            Err(error) => {
                self.publish_health(
                    now,
                    false,
                    Some(DistillationErrorKind::Storage),
                    Some(now.saturating_add(MINUTE)),
                );
                return Err(error.into());
            }
        };
        let eligible_sessions: Vec<&SessionSummary> =
            sessions.iter().filter(|s| learns_from(s)).collect();
        let eligible_ids: HashSet<SessionId> =
            eligible_sessions.iter().map(|s| s.head.spec.id).collect();
        self.retries.retain(|id, _| eligible_ids.contains(id));

        let mut last_error_kind = None;
        for session in eligible_sessions {
            let id = session.head.spec.id;
            if self.retries.get(&id).is_some_and(|r| r.at > now) {
                continue;
            }
            let retry = self.retries.remove(&id);
            let mut distilled = false;
            match self.maintain(kernel, session, now, &mut distilled).await {
                Ok(Progress::Distilled | Progress::CaughtUp) => {}
                Ok(Progress::Waiting) => {
                    if let Some(old) = retry {
                        self.retries.insert(id, old);
                    }
                }
                Err(error) if is_benign_race(&error) => {
                    if let Some(old) = retry {
                        self.retries.insert(id, old);
                    }
                }
                Err(error) => {
                    last_error_kind = Some(classify(&error));
                    let delay = retry.map_or(MINUTE, |r| (r.delay * 2).min(60 * MINUTE));
                    tracing::warn!(session = %id.0, delay_ms = delay, "memory upkeep deferred: {error:#}");
                    self.retries.insert(
                        id,
                        Retry {
                            delay,
                            at: now.saturating_add(delay),
                        },
                    );
                }
            }
            self.publish_current(now, distilled, last_error_kind);
        }
        self.publish_current(now, false, last_error_kind);
        Ok(())
    }

    fn publish_current(
        &mut self,
        now: u64,
        distilled: bool,
        kind: Option<DistillationErrorKind>,
    ) {
        let next_retry = self
            .retries
            .values()
            .map(|r| r.at.max(now.saturating_add(MINUTE)))
            .min();
        self.publish_health(now, distilled, kind, next_retry);
    }

    fn publish_health(
        &mut self,
        now: u64,
        distilled: bool,
        kind: Option<DistillationErrorKind>,
        next_retry: Option<u64>,
    ) {
        let mut next = self.health.borrow().clone();
        if distilled {
            next.last_success_ms = Some(now);
        }
        next.failure = next_retry.map(|next_retry_ms| {
            if next.failure.is_none() {
                self.last_streak_since = now.max(self.last_streak_since.saturating_add(1));
            }
            DistillationFailure {
                since_ms: self.last_streak_since,
                kind: kind
                    .or_else(|| next.failure.as_ref().map(|f| f.kind))
                    .unwrap_or(DistillationErrorKind::Storage),
                sessions: self.retries.len() as u32,
                next_retry_ms,
            }
        });
        self.health.send_if_modified(|current| {
            if *current == next {
                return false;
            }
            *current = next;
            true
        });
    }

    async fn maintain(
        &self,
        kernel: &Kernel,
        session: &SessionSummary,
        now: u64,
        distilled: &mut bool,
    ) -> anyhow::Result<Progress> {
        let id = session.head.spec.id;
        let idle = now.saturating_sub(session.last_activity_ms);
        let days = self.config.decay_after_days;
        let decayed = days > 0 && idle >= u64::from(days) * DAY;
        let policy = &self.config.distill;
        let through = if policy.enabled {
            let due = decayed || idle >= u64::from(policy.idle_minutes) * MINUTE;
            let min_turns = if due { 0 } else { policy.turns };
            self.catch_up(kernel, session, min_turns, distilled).await?
        } else {
            session.through
        };
        let caught_up = through >= session.through;
        if decayed && caught_up {
            // Revalidate activity and outstanding effects inside the tree.
            // Session expiry is separate from memory distillation health.
            if let Err(error) = kernel.expire_session(id, session.version).await {
                if !matches!(
                    error,
                    KernelError::NotFound | KernelError::Rejected(Rejection::Stale | Rejection::Busy)
                ) {
                    tracing::warn!(session = %id.0, "session expiry deferred: {error:#}");
                }
            }
        }
        Ok(match (*distilled, caught_up) {
            (true, _) => Progress::Distilled,
            (false, true) => Progress::CaughtUp,
            (false, false) => Progress::Waiting,
        })
    }

    async fn catch_up(
        &self,
        kernel: &Kernel,
        session: &SessionSummary,
        mut min_turns: u32,
        distilled: &mut bool,
    ) -> anyhow::Result<Seq> {
        let id = session.head.spec.id;
        let mut from = kernel.distilled_through(id).await?;
        for _ in 0..ROUNDS_PER_TICK {
            if from >= session.through {
                break;
            }
            let window = Window::read(kernel, session, from, min_turns, |name| {
                self.tools.distillable(name)
            })
            .await?;
            let through = window.through;
            if through <= from {
                break;
            }
            let has_records = !window.records.is_empty();
            let changes = self
                .propose(kernel, window, session.head.spec.project.as_deref())
                .await?;
            kernel
                .distill(Distillation {
                    session: id,
                    from,
                    through,
                    changes,
                })
                .await?;
            *distilled |= has_records;
            from = through;
            min_turns = 0;
        }
        Ok(from)
    }

    async fn propose(
        &self,
        kernel: &Kernel,
        window: Window,
        project: Option<&str>,
    ) -> anyhow::Result<Vec<DistilledChange>> {
        if window.records.is_empty() {
            return Ok(Vec::new());
        }
        let (pins, records): (Vec<_>, Vec<_>) = window.records.into_iter().unzip();
        let mut query = records
            .iter()
            .filter(|r| r.source != DistillSource::Assistant)
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        query.truncate(query.floor_char_boundary(QUERY_BYTES));
        let mut targets = Vec::new();
        let mut left = CLASS_BYTES;
        let project_scope = Scope::for_source(FactClass::Project, project);
        for class in [FactClass::Personal, FactClass::Feedback, FactClass::Project] {
            if let Some(scope) = Scope::for_source(class, project) {
                let items = known(kernel, class, scope, left).await?;
                left -= items.iter().map(|m| m.text.len()).sum::<usize>();
                targets.extend(items);
            }
        }
        if !query.trim().is_empty() {
            targets.extend(kernel.match_knowledge(query, CLASS_BYTES).await?);
        }
        let positions: HashMap<_, _> = targets.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
        let memories = targets
            .iter()
            .map(|item| KnownMemory {
                class: item.class,
                tier: item.tier,
                text: item.text.clone(),
                merges: item
                    .merges
                    .iter()
                    .filter_map(|m| positions.get(&m.id).copied())
                    .collect(),
            })
            .collect();
        let input = DistillInput {
            has_project: project_scope.is_some(),
            records,
            memories,
        };
        let proposals = self.distiller.propose(&input).await?;
        let (changes, dropped) = validate(&input, proposals);
        for (index, reason) in dropped {
            tracing::info!(change = index, ?reason, "dropped a proposed memory change");
        }
        Ok(changes
            .into_iter()
            .map(|c| resolve(c, &pins, &targets))
            .collect())
    }
}

pub(crate) fn learns_from(session: &SessionSummary) -> bool {
    let spec = &session.head.spec;
    spec.kind == SessionKind::Chat
        && spec.features.contains_feature_id(KNOWLEDGE_MEMORY)
        && session.expired_at_ms.is_none()
        && !session.recovery_blocked
}

async fn known(
    kernel: &Kernel,
    class: FactClass,
    scope: Scope,
    mut left: usize,
) -> anyhow::Result<Vec<Memory>> {
    let mut items = Vec::new();
    let mut after = None;
    loop {
        let page = kernel.memories(Some(class), after, 100).await?;
        for item in page.memories.into_iter().filter(|m| m.scope == scope) {
            if item.text.len() > left {
                return Ok(items);
            }
            left -= item.text.len();
            items.push(item);
        }
        let Some(next) = page.next else {
            return Ok(items);
        };
        after = Some(next);
    }
}

fn resolve(change: Change, pins: &[Seq], targets: &[Memory]) -> DistilledChange {
    let cite = |sources: Vec<usize>| sources.into_iter().map(|i| pins[i]).collect();
    match change {
        Change::Merge {
            memories,
            text,
            sources,
        } => DistilledChange::Merge {
            merges: memories
                .into_iter()
                .map(|i| MergeBasis {
                    id: targets[i].id,
                    revision: targets[i].revision,
                })
                .collect(),
            text,
            sources: cite(sources),
        },
        Change::Add {
            class,
            text,
            sources,
        } => DistilledChange::Add {
            class,
            text,
            sources: cite(sources),
        },
        Change::Update {
            memory,
            text,
            sources,
        } => DistilledChange::Revise {
            id: targets[memory].id,
            expected: targets[memory].revision,
            text,
            sources: cite(sources),
        },
        Change::Forget { memory } => DistilledChange::Forget {
            id: targets[memory].id,
            expected: targets[memory].revision,
        },
    }
}
